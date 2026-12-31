//! The running app: which devices are connected, trusted or asking to pair,
//! and where each packet goes.

use openssl::ssl::SslContext;
use parking_lot::Mutex;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::device::{Device, Paired, Transfer};
use crate::discovery::{Discovery, Tailscale};
use crate::identity::{AnyResult, Identity};
use crate::link::{Link, Origin, Pairing};
use crate::notify::{Context, Notifier, Toast};
use crate::packet::{DeviceInfo, Packet};
use crate::prefs::Prefs;

pub struct App {
    pub identity: Identity,
    pub tls: SslContext,
    pub prefs: Prefs,
    pub discovery: Discovery,
    pub state: Mutex<State>,
    pub notifier: Notifier,
    pub clipboard: crate::clipboard::Clipboard,
    pub audio: crate::audio::Audio,
    pub players: crate::mpris::Players,
    pub input: crate::input::Input,
    pub commands: crate::commands::Commands,
    pub calls: crate::calls::Calls,
    pub web: crate::web::Web,
    pub ui: OnceLock<crate::desktop::Ui>,
    changed: tokio::sync::Notify,
}

#[derive(Default)]
pub struct State {
    pub trusted: HashMap<String, Paired>,
    pub links: HashMap<String, Arc<Link>>,
    pub nearby: HashMap<String, (DeviceInfo, String, u16)>,
    pub devices: HashMap<String, Device>,
    pub transfers: Vec<Transfer>,
    pub selected: Option<String>,
    pub tailscale: Tailscale,
    dialing: HashSet<String>,
    /// Links whose plugins have started, by serial, so each starts once.
    active: HashSet<u64>,
}

impl State {
    pub fn device(&mut self, id: &str) -> &mut Device {
        self.devices.entry(id.to_string()).or_default()
    }

    /// The verified connection to a paired device.
    pub fn link(&self, id: &str) -> Option<&Arc<Link>> {
        self.links.get(id).filter(|l| l.is_paired() && !l.is_closed())
    }

    /// The device waiting for the user to accept it.
    pub fn pair_request(&self) -> Option<&Arc<Link>> {
        self.links.values().filter(|l| l.pairing() == Pairing::RequestedByPeer).min_by_key(|l| l.serial)
    }

    /// Connected paired devices, by name.
    pub fn connected(&self) -> Vec<Arc<Link>> {
        let mut links: Vec<_> = self.links.values().filter(|l| l.is_paired() && !l.is_closed()).cloned().collect();
        links.sort_by_key(|l| l.name().to_lowercase());
        links
    }

    /// The device the tray and quick actions use.
    pub fn primary(&self) -> Option<Arc<Link>> {
        let selected = self.selected.as_deref().and_then(|id| self.link(id)).cloned();
        selected.or_else(|| self.connected().into_iter().next())
    }

    pub fn wants_notifications(&self, id: &str) -> bool {
        self.trusted.get(id).is_some_and(|p| p.notifications)
    }

    pub fn wants_clipboard(&self, id: &str) -> bool {
        self.trusted.get(id).is_some_and(|p| p.clipboard)
    }
}

fn pairings_file() -> std::path::PathBuf {
    crate::paths::data().join("paired-devices.json")
}

impl App {
    pub fn new() -> AnyResult<Arc<Self>> {
        let prefs = Prefs::load(crate::paths::config().join("settings.json"));
        let identity = Identity::load(&crate::paths::data(), prefs.string("deviceName"))?;
        let tls = crate::tls::context(&identity)?;
        let mut state = State::default();
        if let Ok(bytes) = std::fs::read(pairings_file()) {
            match serde_json::from_slice::<Vec<Paired>>(&bytes) {
                Ok(list) => state.trusted = list.into_iter().filter(|p| crate::packet::valid_id(&p.id)).map(|p| (p.id.clone(), p)).collect(),
                Err(error) => {
                    // Keep the unreadable list: overwriting it would lose every pairing.
                    let _ = std::fs::rename(pairings_file(), pairings_file().with_extension("unreadable.json"));
                    crate::log!("[Pairing] Could not read the paired devices: {error}");
                }
            }
        }
        let commands = crate::commands::Commands::load(&prefs);
        Ok(Arc::new(Self {
            identity,
            tls,
            prefs,
            discovery: Discovery::default(),
            state: Mutex::new(state),
            notifier: Notifier::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            players: Default::default(),
            input: Default::default(),
            commands,
            calls: Default::default(),
            web: Default::default(),
            ui: OnceLock::new(),
            changed: tokio::sync::Notify::new(),
        }))
    }

    /// Starts everything that runs in the background.
    pub async fn start(self: Arc<Self>) {
        let ids: Vec<String> = self.state.lock().trusted.keys().cloned().collect();
        for id in ids {
            self.load_saved(&id);
        }
        self.start_notifier().await;
        self.start_clipboard();
        self.start_battery();
        self.start_audio();
        self.start_players();
        crate::drive::clean_up().await;
        self.start_discovery().await;
        if self.prefs.bool("webAccess", false) {
            self.set_web_access(true).await;
        }
        let app = self.clone();
        tokio::spawn(async move {
            loop {
                app.changed.notified().await;
                // One SMS sync can change hundreds of things at once.
                tokio::time::sleep(Duration::from_millis(120)).await;
                crate::status::write(&app);
                if let Some(ui) = app.ui.get() {
                    ui.refresh(&app);
                }
            }
        });
        self.touch();
        crate::log!("[Nearo] Ready as “{}” ({})", self.identity.name.lock(), self.identity.id);
    }

    /// Says something visible has changed.
    pub fn touch(&self) {
        self.changed.notify_one();
    }

    pub fn load_saved(self: &Arc<Self>, id: &str) {
        self.load_contacts(id);
        self.load_calls(id);
        self.load_photos(id);
    }

    // MARK: Trust

    pub fn is_trusted(&self, id: &str, fingerprint: &str) -> bool {
        let mut state = self.state.lock();
        let Some(paired) = state.trusted.get_mut(id) else { return false };
        // The ID is broadcast in the clear and proves nothing; the certificate does.
        if paired.fingerprint != fingerprint {
            crate::log!("[Pairing] {} presented a different certificate than when it was paired", paired.name);
            return false;
        }
        paired.last_seen = Some(crate::util::now());
        self.save_pairings(&state);
        true
    }

    pub fn is_paired(&self, id: &str) -> bool {
        self.state.lock().trusted.contains_key(id)
    }

    fn save_pairings(&self, state: &State) {
        let list: Vec<&Paired> = state.trusted.values().collect();
        let bytes = serde_json::to_vec_pretty(&list).unwrap_or_default();
        if let Err(error) = crate::paths::write_private(&pairings_file(), &bytes) {
            crate::log!("[Pairing] Could not save the paired devices: {error}");
        }
    }

    pub fn trust(&self, link: &Link) {
        let info = link.info();
        crate::log!("[Pairing] Paired with {}", info.name);
        let now = crate::util::now();
        let mut state = self.state.lock();
        let paired = Paired {
            id: info.id.clone(),
            name: info.name.clone(),
            kind: info.kind.clone(),
            fingerprint: link.fingerprint.clone(),
            paired: now,
            last_seen: Some(now),
            clipboard: true,
            notifications: true,
        };
        state.trusted.insert(info.id.clone(), paired);
        self.save_pairings(&state);
    }

    pub fn distrust(&self, id: &str, reason: &str) {
        let mut state = self.state.lock();
        if let Some(paired) = state.trusted.remove(id) {
            crate::log!("[Pairing] Forgot {}: {reason}", paired.name);
            self.save_pairings(&state);
        }
    }

    pub fn set_sync(self: &Arc<Self>, id: &str, clipboard: Option<bool>, notifications: Option<bool>) {
        let link = {
            let mut state = self.state.lock();
            let Some(paired) = state.trusted.get_mut(id) else { return };
            paired.clipboard = clipboard.unwrap_or(paired.clipboard);
            paired.notifications = notifications.unwrap_or(paired.notifications);
            self.save_pairings(&state);
            if notifications == Some(false) {
                state.device(id).notices.clear();
            }
            state.link(id).cloned()
        };
        if let (Some(link), Some(true)) = (link, notifications) {
            link.send(Packet::new("kdeconnect.notification.request", json!({ "request": true })));
        }
        self.touch();
    }

    // MARK: Connections

    pub fn is_connected(&self, id: &str) -> bool {
        self.state.lock().links.get(id).is_some_and(|l| !l.is_closed())
    }

    pub fn connected_hosts(&self) -> HashSet<String> {
        self.state.lock().links.values().map(|l| l.host.clone()).collect()
    }

    /// The device's current verified connection.
    pub fn link(&self, id: &str) -> Option<Arc<Link>> {
        self.state.lock().link(id).cloned()
    }

    pub fn discovered(self: &Arc<Self>, info: DeviceInfo, host: String, port: u16) {
        let paired = {
            let mut state = self.state.lock();
            let known = state.nearby.contains_key(&info.id);
            // Anyone on the network can announce anything, so the list is bounded.
            if !known && state.nearby.len() >= 64 {
                return;
            }
            state.nearby.insert(info.id.clone(), (info.clone(), host.clone(), port));
            if !known {
                self.touch();
            }
            state.trusted.contains_key(&info.id)
        };
        if paired && !self.is_connected(&info.id) {
            self.dial(&info.id, &host, port, false);
        }
    }

    fn dial(self: &Arc<Self>, id: &str, host: &str, port: u16, pair: bool) {
        if !self.state.lock().dialing.insert(id.into()) {
            return;
        }
        let (app, id, host) = (self.clone(), id.to_string(), host.to_string());
        tokio::spawn(async move {
            let connect = tokio::net::TcpStream::connect((host.as_str(), port));
            match tokio::time::timeout(Duration::from_secs(5), connect).await {
                Ok(Ok(socket)) => crate::link::run(app, socket, host, Origin::Outgoing { device: id, pair }).await,
                _ => {
                    crate::log!("[Link] {host}:{port} did not answer");
                    app.dial_failed(&id, &host);
                }
            }
        });
    }

    /// The device may still be able to connect to us, if only one direction is blocked.
    pub fn dial_failed(self: &Arc<Self>, id: &str, host: &str) {
        self.state.lock().dialing.remove(id);
        self.reach_out(id, host);
        self.touch();
    }

    pub fn connected(self: &Arc<Self>, link: &Arc<Link>) {
        let id = link.id().to_string();
        self.note_host(&link.host, &id);
        let old = {
            let mut state = self.state.lock();
            state.dialing.remove(&id);
            state.links.insert(id.clone(), link.clone())
        };
        self.activate(link);
        if let Some(old) = old {
            self.state.lock().active.remove(&old.serial);
            old.close();
        }
        self.touch();
    }

    pub fn disconnected(self: &Arc<Self>, link: &Arc<Link>) {
        let id = link.id().to_string();
        {
            let mut state = self.state.lock();
            state.active.remove(&link.serial);
            if state.links.get(&id).is_none_or(|current| current.serial != link.serial) {
                return;
            }
            state.links.remove(&id);
            if let Some(paired) = state.trusted.get_mut(&id) {
                paired.last_seen = Some(crate::util::now());
                self.save_pairings(&state);
            }
            state.device(&id).disconnected();
        }
        crate::log!("[Link] {} disconnected", link.name());
        self.notifier.dismiss_device(&id);
        self.calls.disconnected(self, &id);
        self.presenter_hide();
        self.drive_disconnected(&id);
        if link.is_paired() && link.info().kind == "phone" {
            self.away_lock(&id, link.name());
        }
        self.touch();
    }

    pub fn pairing_changed(self: &Arc<Self>, link: &Arc<Link>) {
        let id = link.id().to_string();
        let toast = format!("pair-{id}");
        match link.pairing() {
            Pairing::RequestedByPeer => {
                let body = match link.code() {
                    Some(code) => format!("Verification code: {code}\nAccept only if {} shows the same code.", link.name()),
                    None => format!("{} wants to pair with this computer.", link.name()),
                };
                self.notifier.post(Toast {
                    actions: vec![("accept".into(), "Accept".into()), ("reject".into(), "Reject".into())],
                    urgent: true,
                    ..Toast::new(toast, format!("Pairing request from {}", link.name()), body, Context::Pair { device: id, fingerprint: link.fingerprint.clone() })
                });
            }
            Pairing::Paired => {
                self.notifier.dismiss(&toast);
                self.state.lock().device(&id).awaiting_pair = false;
                self.activate(link);
            }
            Pairing::Requested => {}
            Pairing::None => {
                self.notifier.dismiss(&toast);
                let forgotten = {
                    let mut state = self.state.lock();
                    state.active.remove(&link.serial);
                    state.device(&id).awaiting_pair = false;
                    !state.trusted.contains_key(&id)
                };
                if forgotten {
                    self.forget(&id);
                }
            }
        }
        self.touch();
    }

    /// Deletes what was kept about a device once it's no longer paired.
    fn forget(self: &Arc<Self>, id: &str) {
        self.notifier.dismiss_device(id);
        self.drive_forget(id);
        {
            let mut state = self.state.lock();
            if let Some(device) = state.devices.get_mut(id) {
                let awaiting = device.awaiting_pair;
                *device = Device { awaiting_pair: awaiting, ..Device::default() };
            }
            state.transfers.retain(|t| t.device != id);
        }
        let data = crate::paths::data();
        let _ = std::fs::remove_dir_all(data.join("contacts").join(id));
        let _ = std::fs::remove_file(data.join("calls").join(format!("{id}.json")));
        let _ = std::fs::remove_file(data.join("known-hosts").join(id));
        let cache = crate::paths::cache();
        let _ = std::fs::remove_file(cache.join("photos").join(format!("{id}.json")));
        let _ = std::fs::remove_dir_all(cache.join("thumbnails").join(id));
        let _ = std::fs::remove_file(cache.join("wallpapers").join(format!("{id}.jpg")));
    }

    // MARK: Pairing from the interface

    pub fn pair(self: &Arc<Self>, id: &str) {
        let (link, endpoint) = {
            let mut state = self.state.lock();
            state.device(id).awaiting_pair = true;
            (state.links.get(id).filter(|l| !l.is_closed()).cloned(), state.nearby.get(id).cloned())
        };
        match (link, endpoint) {
            (Some(link), _) => link.request_pairing(self),
            (None, Some((_, host, port))) => self.dial(id, &host, port, true),
            _ => self.state.lock().device(id).awaiting_pair = false,
        }
        self.touch();
        let (app, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(40)).await;
            app.state.lock().device(&id).awaiting_pair = false;
            app.touch();
        });
    }

    /// Accepts only the request the user saw: another device may have asked since.
    pub fn answer_pair(self: &Arc<Self>, id: &str, fingerprint: &str, accept: bool) -> bool {
        let link = self.state.lock().links.get(id).cloned();
        let Some(link) = link.filter(|l| l.fingerprint == fingerprint && l.pairing() == Pairing::RequestedByPeer) else { return false };
        if accept {
            link.accept_pairing(self);
        } else {
            link.end_pairing(self);
        }
        true
    }

    pub fn unpair(self: &Arc<Self>, id: &str) {
        self.distrust(id, "unpaired on this computer");
        let link = self.state.lock().links.get(id).cloned();
        match link {
            Some(link) => link.end_pairing(self),
            None => self.forget(id),
        }
        self.touch();
    }

    pub fn rename(&self, name: &str) {
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(32).collect();
        if !name.is_empty() {
            *self.identity.name.lock() = name.clone();
            self.prefs.set("deviceName", name);
            self.advertise();
        }
    }

    // MARK: Packets

    /// Starts the plugins of a verified connection.
    fn activate(self: &Arc<Self>, link: &Arc<Link>) {
        if !link.is_paired() {
            return;
        }
        let id = link.id().to_string();
        {
            let mut state = self.state.lock();
            if state.links.get(&id).is_none_or(|l| l.serial != link.serial) || !state.active.insert(link.serial) {
                return;
            }
            state.device(&id).awaiting_pair = false;
            if state.selected.is_none() {
                state.selected = Some(id.clone());
            }
        }
        self.load_saved(&id);
        if self.state.lock().wants_notifications(&id) {
            link.send(Packet::new("kdeconnect.notification.request", json!({ "request": true })));
        }
        if let Some(battery) = crate::battery::read() {
            link.send(battery_packet(battery));
        }
        link.send(Packet::new("kdeconnect.mpris.request", json!({ "requestPlayerList": true })));
        link.send(Packet::new("kdeconnect.systemvolume.request", json!({ "requestSinks": true })));
        link.send(Packet::new("kdeconnect.mousepad.keyboardstate", json!({ "state": true, "nearoInputPlatform": "linux" })));
        link.send(Packet::new("kdeconnect.sms.request_conversations", json!({})));
        link.send(Packet::new("kdeconnect.contacts.request_all_uids_timestamps", json!({})));
        link.send(self.commands.list());
        self.audio.greet(self, link);
        self.drive_connected(&id);
        self.touch();
    }

    pub fn receive(self: &Arc<Self>, link: &Arc<Link>, packet: Packet) {
        // A replaced connection may still deliver what was already on its way.
        if !self.state.lock().active.contains(&link.serial) {
            return;
        }
        match packet.kind.as_str() {
            "kdeconnect.ping" => self.on_ping(link, &packet),
            "kdeconnect.battery" => self.on_battery(link, &packet),
            "kdeconnect.connectivity_report" => self.on_signal(link, &packet),
            "kdeconnect.notification" => self.on_notification(link, &packet),
            "kdeconnect.clipboard" | "kdeconnect.clipboard.connect" => self.on_clipboard(link, &packet),
            "kdeconnect.mpris" => self.on_phone_media(link, &packet),
            "kdeconnect.mpris.request" => self.on_media_request(link, packet.clone()),
            "kdeconnect.systemvolume" => self.on_sinks(link, &packet),
            "kdeconnect.systemvolume.request" => self.on_volume_request(link, packet.clone()),
            "kdeconnect.telephony" => self.on_telephony(link, &packet),
            "kdeconnect.share.request" => self.on_share(link, &packet),
            "kdeconnect.mousepad.request" => self.on_input(link, &packet),
            "kdeconnect.presenter" => self.on_presenter(&packet),
            "kdeconnect.sms.messages" => self.on_messages(link, &packet),
            "kdeconnect.contacts.response_uids_timestamps" => self.on_contact_index(link, &packet),
            "kdeconnect.contacts.response_vcards" => self.on_contact_cards(link, &packet),
            "kdeconnect.sftp" => self.on_sftp(link, &packet),
            "kdeconnect.runcommand.request" => self.on_command(link, &packet),
            "kdeconnect.findmyphone.request" => self.toggle_ring(link.name()),
            _ => {}
        }
    }

    fn start_battery(self: &Arc<Self>) {
        let app = self.clone();
        tokio::spawn(async move {
            let mut last = crate::battery::read();
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let now = crate::battery::read();
                if now != last {
                    last = now;
                    let links = app.state.lock().connected();
                    for (link, battery) in links.iter().zip(std::iter::repeat(now)).filter_map(|(l, b)| Some((l, b?))) {
                        link.send(battery_packet(battery));
                    }
                }
            }
        });
    }
}

fn battery_packet(battery: crate::battery::Battery) -> Packet {
    let low = !battery.charging && battery.charge <= 15;
    Packet::new(
        "kdeconnect.battery",
        json!({ "currentCharge": battery.charge, "isCharging": battery.charging, "batteryQuantity": battery.count, "thresholdEvent": i32::from(low) }),
    )
}
