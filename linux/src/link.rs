//! One encrypted connection to a device, and its pairing state.

use openssl::x509::X509;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use crate::identity::{fingerprint, pairing_code};
use crate::packet::{DeviceInfo, Packet};
use crate::service::App;
use crate::tls::{self, Role};

const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
const WRITE_LIMIT: Duration = Duration::from_secs(15);
/// The unencrypted line that opens a connection.
const MAX_HELLO: usize = 64 * 1024;
/// Large SMS syncs reach a few MB; beyond this the peer is broken or hostile.
const MAX_PACKET: usize = 32 * 1024 * 1024;
const PAIRING_LIMIT: Duration = Duration::from_secs(30);
/// As in KDE Connect: an old request can't be replayed later.
const MAX_CLOCK_DIFFERENCE: i64 = 30 * 60;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Pairing {
    None,
    Requested,
    RequestedByPeer,
    Paired,
}

struct PairState {
    state: Pairing,
    code: Option<String>,
    /// Raised on every change, so an old timeout can't touch a newer request.
    round: u64,
}

pub struct Link {
    pub serial: u64,
    pub host: String,
    pub certificate: X509,
    pub fingerprint: String,
    info: OnceLock<DeviceInfo>,
    pair: Mutex<PairState>,
    outbox: mpsc::UnboundedSender<Option<Vec<u8>>>,
    closed: AtomicBool,
}

static SERIAL: AtomicU64 = AtomicU64::new(1);

impl Link {
    pub fn info(&self) -> &DeviceInfo {
        self.info.get().expect("a link is only shared once the device has identified itself")
    }

    pub fn id(&self) -> &str {
        &self.info().id
    }

    pub fn name(&self) -> &str {
        &self.info().name
    }

    pub fn pairing(&self) -> Pairing {
        self.pair.lock().state
    }

    pub fn is_paired(&self) -> bool {
        self.pairing() == Pairing::Paired
    }

    pub fn code(&self) -> Option<String> {
        self.pair.lock().code.clone()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn send(&self, packet: Packet) {
        let _ = self.outbox.send(Some(packet.wire()));
    }

    /// Closes after everything already queued has been written.
    pub fn close(&self) {
        let _ = self.outbox.send(None);
    }

    fn set(&self, state: Pairing, code: Option<String>) -> u64 {
        let mut pair = self.pair.lock();
        pair.state = state;
        pair.code = code;
        pair.round += 1;
        pair.round
    }

    // MARK: Pairing

    /// Asks the device to pair, or accepts if it asked first.
    pub fn request_pairing(self: &Arc<Self>, app: &Arc<App>) {
        match self.pairing() {
            Pairing::RequestedByPeer => return self.accept_pairing(app),
            Pairing::None => {}
            _ => return,
        }
        let timestamp = crate::util::now() as i64;
        let code = pairing_code(&app.identity.certificate, &self.certificate, timestamp);
        let round = self.set(Pairing::Requested, code);
        self.expire(app, round);
        self.send(Packet::new("kdeconnect.pair", serde_json::json!({ "pair": true, "timestamp": timestamp })));
        app.pairing_changed(self);
    }

    pub fn accept_pairing(self: &Arc<Self>, app: &Arc<App>) {
        if self.pairing() != Pairing::RequestedByPeer {
            return;
        }
        // An accept carries no timestamp; with one, a paired peer would read a new request.
        self.send(Packet::new("kdeconnect.pair", serde_json::json!({ "pair": true })));
        self.complete(app);
    }

    /// Declines a request, cancels ours, or unpairs.
    pub fn end_pairing(self: &Arc<Self>, app: &Arc<App>) {
        self.send(Packet::new("kdeconnect.pair", serde_json::json!({ "pair": false })));
        self.set(Pairing::None, None);
        app.pairing_changed(self);
        self.close();
    }

    fn complete(self: &Arc<Self>, app: &Arc<App>) {
        self.set(Pairing::Paired, None);
        app.trust(self);
        app.pairing_changed(self);
    }

    fn expire(self: &Arc<Self>, app: &Arc<App>, round: u64) {
        let (link, app) = (self.clone(), app.clone());
        tokio::spawn(async move {
            tokio::time::sleep(PAIRING_LIMIT).await;
            {
                let mut pair = link.pair.lock();
                if pair.round != round {
                    return;
                }
                pair.state = Pairing::None;
                pair.code = None;
                pair.round += 1;
            }
            crate::log!("[Pairing] {} did not answer in time", link.name());
            app.pairing_changed(&link);
        });
    }

    fn handle_pairing(self: &Arc<Self>, app: &Arc<App>, packet: &Packet) {
        let state = self.pairing();
        if packet.is("pair") {
            match state {
                Pairing::Requested => self.complete(app),
                Pairing::RequestedByPeer => {}
                Pairing::Paired if !packet.has("timestamp") => {}
                Pairing::Paired | Pairing::None => {
                    if state == Pairing::Paired {
                        // Its certificate matched, so this is the real device: it forgot us.
                        crate::log!("[Pairing] {} asks to pair again", self.name());
                        app.distrust(self.id(), "the device asked to pair again");
                        self.set(Pairing::None, None);
                        app.pairing_changed(self);
                    }
                    let timestamp = packet.int("timestamp", 0);
                    let apart = (timestamp - crate::util::now() as i64).abs();
                    if timestamp <= 0 || apart > MAX_CLOCK_DIFFERENCE {
                        crate::log!("[Pairing] Ignored {}: the clocks are {apart} s apart", self.name());
                        return;
                    }
                    let code = pairing_code(&app.identity.certificate, &self.certificate, timestamp);
                    let round = self.set(Pairing::RequestedByPeer, code);
                    self.expire(app, round);
                    app.pairing_changed(self);
                }
            }
        } else {
            if state == Pairing::None {
                return;
            }
            // Only a verified device reaches Paired, so an impostor can't unpair the real one.
            if state == Pairing::Paired {
                app.distrust(self.id(), "the device unpaired");
            }
            self.set(Pairing::None, None);
            app.pairing_changed(self);
            self.close();
        }
    }
}

/// How a connection began.
pub enum Origin {
    /// We called `device`; ask it to pair straight away if `pair` is set.
    Outgoing { device: String, pair: bool },
    Incoming,
}

/// Runs a connection from handshake to close.
pub async fn run(app: Arc<App>, socket: TcpStream, host: String, origin: Origin) {
    let result = establish(&app, socket, &host, &origin).await;
    if let Err(error) = result {
        crate::log!("[Link] {host}: {error}");
        if let Origin::Outgoing { device, .. } = origin {
            app.dial_failed(&device, &host);
        }
    }
}

async fn establish(app: &Arc<App>, mut socket: TcpStream, host: &str, origin: &Origin) -> crate::identity::AnyResult<()> {
    tls::detect_dead_peer(&socket);
    // In KDE Connect whoever opened the TCP connection acts as the TLS server.
    let (role, claimed) = match origin {
        Origin::Outgoing { device, .. } => {
            socket.write_all(&app.identity.hello(device)).await?;
            (Role::Server, device.clone())
        }
        Origin::Incoming => {
            let line = tokio::time::timeout(Duration::from_secs(5), read_hello(&mut socket)).await.map_err(|_| "no identity in time")??;
            let info = serde_json::from_slice::<Packet>(&line).ok().and_then(|p| DeviceInfo::from(&p)).ok_or("not a KDE Connect device")?;
            (Role::Client, info.id)
        }
    };
    if claimed == app.identity.id {
        return Err("that is this computer".into());
    }
    let (stream, certificate) = tls::handshake(&app.tls, socket, role, HANDSHAKE_LIMIT).await?;
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (outbox, mut queue) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
    outbox.send(Some(app.identity.full().wire())).ok();

    let link = Arc::new(Link {
        serial: SERIAL.fetch_add(1, Ordering::Relaxed),
        host: host.to_string(),
        fingerprint: fingerprint(&certificate),
        certificate,
        info: OnceLock::new(),
        pair: Mutex::new(PairState { state: Pairing::None, code: None, round: 0 }),
        outbox,
        closed: AtomicBool::new(false),
    });

    let writing = async {
        while let Some(Some(bytes)) = queue.recv().await {
            let write = async {
                writer.write_all(&bytes).await?;
                writer.flush().await
            };
            if !matches!(tokio::time::timeout(WRITE_LIMIT, write).await, Ok(Ok(()))) {
                break;
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), writer.shutdown()).await;
    };
    let reading = async {
        let mut buffer: Vec<u8> = Vec::with_capacity(16 * 1024);
        let mut searched = 0;
        // A peer that never identifies itself doesn't get to hold the connection.
        let deadline = tokio::time::Instant::now() + HANDSHAKE_LIMIT;
        loop {
            let read = reader.read_buf(&mut buffer);
            let count = if link.info.get().is_none() {
                match tokio::time::timeout_at(deadline, read).await {
                    Ok(count) => count,
                    Err(_) => return,
                }
            } else {
                read.await
            };
            if !matches!(count, Ok(n) if n > 0) {
                return;
            }
            let mut start = 0;
            while let Some(offset) = buffer[searched..].iter().position(|b| *b == b'\n') {
                let end = searched + offset;
                if let Ok(packet) = serde_json::from_slice::<Packet>(&buffer[start..end]) {
                    if !receive(app, &link, &claimed, origin, packet) {
                        return;
                    }
                }
                start = end + 1;
                searched = start;
            }
            buffer.drain(..start);
            searched = buffer.len();
            if buffer.len() > MAX_PACKET {
                crate::log!("[Link] {host}: dropped, a packet was too large");
                return;
            }
        }
    };
    tokio::select! { _ = writing => {}, _ = reading => {} }

    link.closed.store(true, Ordering::Relaxed);
    if link.info.get().is_some() {
        link.pair.lock().round += 1;
        app.disconnected(&link);
        Ok(())
    } else {
        Err("closed before the device identified itself".into())
    }
}

/// Handles one packet. Returns false when the connection must end.
fn receive(app: &Arc<App>, link: &Arc<Link>, claimed: &str, origin: &Origin, packet: Packet) -> bool {
    if link.info.get().is_none() {
        let Some(info) = DeviceInfo::from(&packet) else { return true };
        if info.id != claimed {
            crate::log!("[Link] {}: the device changed its ID while connecting", link.host);
            return false;
        }
        let trusted = app.is_trusted(&info.id, &link.fingerprint);
        crate::log!("[Link] Connected to {} ({})", info.name, if trusted { "paired" } else { "not paired" });
        let _ = link.info.set(info);
        if trusted {
            link.set(Pairing::Paired, None);
        }
        app.connected(link);
        if matches!(origin, Origin::Outgoing { pair: true, .. }) && !trusted {
            link.request_pairing(app);
        }
        return true;
    }
    if packet.kind == "kdeconnect.pair" {
        link.handle_pairing(app, &packet);
    } else if link.is_paired() {
        app.receive(link, packet);
    }
    true
}

/// Reads byte by byte up to the newline: the bytes after it belong to TLS.
async fn read_hello(socket: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::with_capacity(1024);
    loop {
        match socket.read_u8().await? {
            b'\n' => return Ok(line),
            byte => line.push(byte),
        }
        if line.len() > MAX_HELLO {
            return Err(std::io::Error::other("the identity line is too long"));
        }
    }
}
