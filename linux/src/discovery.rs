//! Finding devices: UDP announcements, mDNS and, optionally, Tailscale.

use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, UdpSocket};

use crate::packet::{DeviceInfo, Packet};
use crate::service::App;

const PORT: u16 = 1716;
const SERVICE: &str = "_kdeconnect._udp.local.";

#[derive(Default)]
pub struct Discovery {
    socket: std::sync::OnceLock<UdpSocket>,
    state: Mutex<State>,
    mdns: std::sync::OnceLock<mdns_sd::ServiceDaemon>,
}

#[derive(Default)]
struct State {
    /// Addresses that answered before or were typed in.
    known: BTreeSet<String>,
    tailscale: BTreeSet<String>,
    /// Which device each address belongs to. Android answers any announcement
    /// by opening a new connection, so connected devices are left alone.
    owners: HashMap<String, String>,
    answered: HashMap<String, Instant>,
    announced: HashMap<String, Instant>,
    reaching: HashSet<String>,
}

#[derive(Clone, PartialEq, Default)]
pub enum Tailscale {
    #[default]
    NotInstalled,
    NotRunning,
    Running { ip: String, phones: Vec<(String, String)> },
}

impl App {
    /// Opens the listening sockets and starts looking for devices.
    pub async fn start_discovery(self: &Arc<Self>) {
        {
            let mut state = self.discovery.state.lock();
            for address in self.prefs.get("manualPeers").and_then(|v| v.as_array().cloned()).unwrap_or_default() {
                state.known.extend(address.as_str().map(str::to_owned));
            }
            state.known.extend(self.prefs.string("lastPeer"));
            for (host, owner) in self.prefs.get("hostOwners").and_then(|v| v.as_object().cloned()).unwrap_or_default() {
                state.owners.insert(host, owner.as_str().unwrap_or_default().into());
            }
        }

        // 1716 is KDE Connect's own port; walk up when it's taken.
        for port in PORT..=1764 {
            if let Ok(listener) = TcpListener::bind(("0.0.0.0", port)).await {
                self.identity.tcp_port.store(port, std::sync::atomic::Ordering::Relaxed);
                crate::log!("[Discovery] Listening for devices on TCP port {port}");
                tokio::spawn(self.clone().accept(listener));
                break;
            }
        }
        match open_socket() {
            Ok(socket) => {
                let _ = self.discovery.socket.set(socket);
                tokio::spawn(self.clone().listen());
            }
            Err(error) => crate::log!("[Discovery] No UDP discovery: {error}"),
        }
        self.start_mdns();

        let app = self.clone();
        tokio::spawn(async move {
            app.announce(false, false).await;
            tokio::time::sleep(Duration::from_secs(15)).await;
            loop {
                app.announce(true, false).await;
                tokio::time::sleep(Duration::from_secs(45)).await;
            }
        });
        let app = self.clone();
        tokio::spawn(async move {
            loop {
                app.refresh_tailscale().await;
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });
    }

    async fn accept(self: Arc<Self>, listener: TcpListener) {
        // Unfinished handshakes are bounded so strangers can't exhaust us.
        let slots = Arc::new(tokio::sync::Semaphore::new(64));
        loop {
            let Ok((socket, address)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
            let app = self.clone();
            tokio::spawn(async move {
                crate::link::run(app, socket, address.ip().to_string(), crate::link::Origin::Incoming).await;
                drop(slot);
            });
        }
    }

    async fn listen(self: Arc<Self>) {
        let Some(socket) = self.discovery.socket.get() else { return };
        let mut buffer = vec![0u8; 16 * 1024];
        loop {
            let Ok((count, sender)) = socket.recv_from(&mut buffer).await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let Some(info) = serde_json::from_slice::<Packet>(&buffer[..count]).ok().and_then(|p| DeviceInfo::from(&p)) else { continue };
            if info.id == self.identity.id {
                continue;
            }
            let host = sender.ip().to_string();
            self.note_host(&host, &info.id);
            let answer = {
                let mut state = self.discovery.state.lock();
                if state.known.insert(host.clone()) && state.known.len() > 64 {
                    state.known.pop_first();
                }
                let recent = state.answered.get(&host).is_some_and(|t| t.elapsed() < Duration::from_secs(30));
                let answer = !recent && !self.is_connected(&info.id);
                if answer {
                    state.answered.insert(host.clone(), Instant::now());
                }
                answer
            };
            if self.prefs.string("lastPeer").as_deref() != Some(&host) {
                self.prefs.set("lastPeer", host.clone());
            }
            if answer {
                self.announce_to(&host, true).await;
            }
            let port = info.tcp_port.unwrap_or(PORT);
            self.discovered(info, host, port);
        }
    }

    pub fn note_host(&self, host: &str, device: &str) {
        let mut state = self.discovery.state.lock();
        if state.owners.get(host).map(String::as_str) == Some(device) {
            return;
        }
        if state.owners.len() >= 64 {
            state.owners.clear();
        }
        state.owners.insert(host.into(), device.into());
        self.prefs.set("hostOwners", json!(state.owners));
    }

    fn belongs_to_connected(&self, host: &str, owners: &HashMap<String, String>) -> bool {
        self.connected_hosts().contains(host) || owners.get(host).is_some_and(|id| self.is_connected(id))
    }

    /// Announces this computer. `routine` leaves connected devices alone;
    /// `sweep` also tries every address on small local networks.
    pub async fn announce(&self, routine: bool, sweep: bool) {
        let mut targets: Vec<String> = {
            let state = self.discovery.state.lock();
            state.known.union(&state.tailscale).cloned().collect()
        };
        let networks = networks();
        if !routine || self.connected_hosts().is_empty() {
            targets.extend(networks.iter().map(|n| n.broadcast.to_string()));
            if networks.is_empty() {
                targets.push("255.255.255.255".into());
            }
        }
        targets.extend(neighbours());
        if routine {
            let owners = self.discovery.state.lock().owners.clone();
            targets.retain(|host| !self.belongs_to_connected(host, &owners));
        }
        if sweep {
            for network in &networks {
                targets.extend(network.hosts());
            }
        }
        let mut seen = HashSet::new();
        let message = self.identity.announcement();
        for (index, host) in targets.into_iter().filter(|h| seen.insert(h.clone())).enumerate() {
            self.datagram(&message, &host).await;
            if index % 64 == 63 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    /// Announces to one address, at most every ten seconds when `throttled`.
    pub async fn announce_to(&self, host: &str, throttled: bool) {
        {
            let mut state = self.discovery.state.lock();
            let recent = state.announced.get(host).is_some_and(|t| t.elapsed() < Duration::from_secs(10));
            if throttled && recent {
                return;
            }
            state.announced.insert(host.into(), Instant::now());
        }
        self.datagram(&self.identity.announcement(), host).await;
    }

    async fn datagram(&self, message: &[u8], host: &str) {
        if let (Some(socket), Ok(address)) = (self.discovery.socket.get(), host.parse::<Ipv4Addr>()) {
            let _ = socket.send_to(message, SocketAddrV4::new(address, PORT)).await;
        }
    }

    /// Invites a paired device to connect, a few times: a phone that has just
    /// rejoined the network isn't reachable straight away.
    pub fn reach_out(self: &Arc<Self>, device: &str, host: &str) {
        let key = format!("{device}@{host}");
        if self.is_connected(device) || !self.discovery.state.lock().reaching.insert(key.clone()) {
            return;
        }
        self.note_host(host, device);
        let (app, device, host) = (self.clone(), device.to_string(), host.to_string());
        tokio::spawn(async move {
            let mut elapsed = 0.0;
            for second in [0.0, 0.5, 1.0, 1.5, 2.0, 5.0, 10.0, 21.0, 30.0, 45.0] {
                tokio::time::sleep(Duration::from_secs_f64(second - elapsed)).await;
                elapsed = second;
                if app.is_connected(&device) {
                    break;
                }
                app.announce_to(&host, false).await;
            }
            app.discovery.state.lock().reaching.remove(&key);
        });
    }

    /// Adds a device by address or host name. Returns false if it doesn't resolve.
    pub async fn add_peer(self: &Arc<Self>, address: &str) -> bool {
        let Ok(found) = tokio::net::lookup_host((address.trim(), PORT)).await else { return false };
        let Some(ip) = found.filter_map(|a| match a.ip() { IpAddr::V4(ip) => Some(ip.to_string()), _ => None }).next() else { return false };
        let added = {
            let mut state = self.discovery.state.lock();
            state.known.insert(ip.clone())
        };
        if added {
            let mut list = self.prefs.get("manualPeers").and_then(|v| v.as_array().cloned()).unwrap_or_default();
            list.push(json!(ip));
            self.prefs.set("manualPeers", Value::Array(list));
        }
        self.announce_to(&ip, false).await;
        true
    }

    // MARK: mDNS

    fn start_mdns(self: &Arc<Self>) {
        let daemon = match mdns_sd::ServiceDaemon::new() {
            Ok(daemon) => daemon,
            Err(error) => return crate::log!("[mDNS] Not available: {error}"),
        };
        let browser = daemon.browse(SERVICE);
        let _ = self.discovery.mdns.set(daemon);
        self.advertise();
        let Ok(browser) = browser else { return };
        let app = self.clone();
        tokio::spawn(async move {
            while let Ok(event) = browser.recv_async().await {
                let mdns_sd::ServiceEvent::ServiceResolved(service) = event else { continue };
                let id = service.get_property_val_str("id").map(str::to_owned);
                let id = id.unwrap_or_else(|| service.get_fullname().split('.').next().unwrap_or_default().into());
                if id == app.identity.id || !crate::packet::valid_id(&id) {
                    continue;
                }
                let Some(host) = service.get_addresses_v4().into_iter().next().map(|a| a.to_string()) else { continue };
                if app.is_paired(&id) {
                    app.reach_out(&id, &host);
                } else if !app.is_connected(&id) {
                    app.announce_to(&host, true).await;
                }
            }
        });
    }

    /// Publishes the service, or updates it after the name changed.
    pub fn advertise(&self) {
        let Some(daemon) = self.discovery.mdns.get() else { return };
        let name = self.identity.name.lock().clone();
        let properties = [("id", self.identity.id.as_str()), ("name", &name), ("type", self.identity.kind), ("protocol", "8")];
        let port = self.identity.tcp_port.load(std::sync::atomic::Ordering::Relaxed);
        let host = format!("nearo-{}.local.", &self.identity.id[..8.min(self.identity.id.len())]);
        match mdns_sd::ServiceInfo::new(SERVICE, &self.identity.id, &host, "", port, &properties[..]) {
            Ok(service) => {
                if let Err(error) = daemon.register(service.enable_addr_auto()) {
                    crate::log!("[mDNS] Could not advertise: {error}");
                }
            }
            Err(error) => crate::log!("[mDNS] Could not advertise: {error}"),
        }
    }

    pub fn stop_mdns(&self) {
        if let Some(daemon) = self.discovery.mdns.get() {
            let _ = daemon.shutdown();
        }
    }

    // MARK: Tailscale

    pub async fn refresh_tailscale(&self) {
        let enabled = self.prefs.bool("tailscale", true);
        let status = if !crate::util::in_path("tailscale") {
            Tailscale::NotInstalled
        } else {
            let json = crate::util::output("tailscale", &["status", "--json"], 4).await;
            json.and_then(|text| serde_json::from_str(&text).ok()).and_then(|v| tailnet(&v)).unwrap_or(Tailscale::NotRunning)
        };
        let targets: BTreeSet<String> = match &status {
            Tailscale::Running { phones, .. } if enabled => phones.iter().map(|(_, ip)| ip.clone()).collect(),
            _ => BTreeSet::new(),
        };
        let added: Vec<String> = {
            let mut state = self.discovery.state.lock();
            let owners = state.owners.clone();
            let added = targets.difference(&state.tailscale).filter(|h| !self.belongs_to_connected(h, &owners)).cloned().collect();
            state.tailscale = targets;
            added
        };
        for host in added {
            self.announce_to(&host, true).await;
        }
        let mut state = self.state.lock();
        if state.tailscale != status {
            state.tailscale = status;
        }
    }
}

/// The user's own phones that are online. Machines other people shared into
/// the network must not receive this computer's identity.
fn tailnet(status: &Value) -> Option<Tailscale> {
    let first_v4 = |v: &Value| v["TailscaleIPs"].as_array()?.iter().filter_map(Value::as_str).find(|ip| !ip.contains(':')).map(str::to_owned);
    if status["BackendState"] != "Running" {
        return None;
    }
    let me = &status["Self"];
    let ip = first_v4(me)?;
    let mut phones: Vec<(String, String)> = status["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|peers| peers.values())
        .filter(|peer| peer["Online"] == true && peer["UserID"] == me["UserID"])
        .filter(|peer| matches!(peer["OS"].as_str().map(str::to_lowercase).as_deref(), Some("android" | "ios")))
        .filter_map(|peer| Some((peer["HostName"].as_str()?.to_string(), first_v4(peer)?)))
        .collect();
    phones.sort();
    Some(Tailscale::Running { ip, phones })
}

/// Shares the port with KDE Connect if that is running too.
fn open_socket() -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(true)?;
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, PORT).into())?;
    UdpSocket::from_std(socket.into())
}

struct Network {
    own: u32,
    mask: u32,
    broadcast: Ipv4Addr,
}

impl Network {
    /// Every other address, on networks of up to about a thousand.
    fn hosts(&self) -> Vec<String> {
        let bits = !self.mask;
        if !(3..=1023).contains(&bits) {
            return Vec::new();
        }
        let network = self.own & self.mask;
        (1..bits).map(|n| network | n).filter(|a| *a != self.own).map(|a| Ipv4Addr::from(a).to_string()).collect()
    }
}

fn networks() -> Vec<Network> {
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    interfaces
        .into_iter()
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) if !v4.ip.is_loopback() => {
                Some(Network { own: v4.ip.into(), mask: v4.netmask.into(), broadcast: v4.broadcast? })
            }
            _ => None,
        })
        .collect()
}

/// Devices the kernel has recently talked to on the local network.
fn neighbours() -> Vec<String> {
    let table = std::fs::read_to_string("/proc/net/arp").unwrap_or_default();
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let complete = fields.get(2).is_some_and(|flags| *flags != "0x0");
            complete.then(|| fields[0].to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_users_own_phones_are_contacted() {
        let status = json!({
            "BackendState": "Running",
            "Self": { "UserID": 1, "TailscaleIPs": ["100.64.0.1", "fd7a::1"] },
            "Peer": {
                "a": { "UserID": 1, "OS": "android", "Online": true, "HostName": "Pixel", "TailscaleIPs": ["100.64.0.2"] },
                "b": { "UserID": 2, "OS": "android", "Online": true, "HostName": "Guest", "TailscaleIPs": ["100.64.0.3"] },
                "c": { "UserID": 1, "OS": "linux", "Online": true, "HostName": "Server", "TailscaleIPs": ["100.64.0.4"] },
                "d": { "UserID": 1, "OS": "android", "Online": false, "HostName": "Old", "TailscaleIPs": ["100.64.0.5"] }
            }
        });
        let expected = Tailscale::Running { ip: "100.64.0.1".into(), phones: vec![("Pixel".into(), "100.64.0.2".into())] };
        assert!(tailnet(&status) == Some(expected));
    }

    #[test]
    fn a_sweep_skips_this_computer_and_large_networks() {
        let home = Network { own: 0xC0A80105, mask: 0xFFFFFF00, broadcast: Ipv4Addr::BROADCAST };
        assert_eq!(home.hosts().len(), 253);
        let campus = Network { own: 0x0A000005, mask: 0xFF000000, broadcast: Ipv4Addr::BROADCAST };
        assert!(campus.hosts().is_empty());
    }
}
