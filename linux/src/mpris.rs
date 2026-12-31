//! The phone's Multimedia control for whatever is playing on this computer.
//! Like the Mac app, the phone sees one player, which follows the active one.

use futures_util::StreamExt;
use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::link::Link;
use crate::packet::Packet;
use crate::service::App;

const NAME: &str = "This computer";
const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Playing {
    pub bus: String,
    pub title: String,
    artist: String,
    album: String,
    art: String,
    pub playing: bool,
    /// Milliseconds.
    position: i64,
    length: i64,
    seekable: bool,
    track: String,
}

#[derive(Default)]
pub struct Players {
    /// The player used last, kept while it's paused.
    current: Mutex<Option<Playing>>,
    requests: OnceLock<UnboundedSender<(Arc<Link>, Packet)>>,
}

type Properties = HashMap<String, OwnedValue>;

fn text(properties: &Properties, key: &str) -> String {
    properties.get(key).and_then(|v| <&str>::try_from(v).ok()).unwrap_or_default().to_string()
}

fn number(value: Option<&OwnedValue>) -> i64 {
    let Some(value) = value else { return 0 };
    let as_u64 = || u64::try_from(value).ok().map(|n| n as i64);
    let as_f64 = || f64::try_from(value).ok().map(|n| n as i64);
    i64::try_from(value).ok().or_else(as_u64).or_else(as_f64).unwrap_or(0)
}

/// Every media player, playing ones first.
pub async fn players() -> Vec<Playing> {
    let Some(bus) = crate::bus::session().await else { return Vec::new() };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(bus).await else { return Vec::new() };
    let names = dbus.list_names().await.unwrap_or_default();
    let mut found = Vec::new();
    for name in names.iter().map(|n| n.as_str()).filter(|n| n.starts_with(PREFIX)) {
        // Stand-ins for players elsewhere, including the phone itself.
        if name.contains("kdeconnect") || name.contains("playerctld") || name.contains("GSConnect") {
            continue;
        }
        let read = bus.call_method(Some(name), PATH, Some("org.freedesktop.DBus.Properties"), "GetAll", &(PLAYER,));
        let Ok(Ok(reply)) = tokio::time::timeout(Duration::from_secs(1), read).await else { continue };
        let Ok(properties) = reply.body().deserialize::<Properties>() else { continue };
        let metadata: Properties = properties.get("Metadata").and_then(|v| v.try_clone().ok()).and_then(|v| v.try_into().ok()).unwrap_or_default();
        let artists = metadata.get("xesam:artist").and_then(|v| v.try_clone().ok()).and_then(|v| Vec::<String>::try_from(v).ok());
        let track = metadata.get("mpris:trackid").map(|v| match &**v {
            Value::ObjectPath(path) => path.to_string(),
            Value::Str(text) => text.to_string(),
            _ => String::new(),
        });
        found.push(Playing {
            bus: name.into(),
            title: text(&metadata, "xesam:title"),
            artist: artists.unwrap_or_default().join(", "),
            album: text(&metadata, "xesam:album"),
            art: text(&metadata, "mpris:artUrl"),
            playing: text(&properties, "PlaybackStatus") == "Playing",
            position: number(properties.get("Position")) / 1000,
            length: number(metadata.get("mpris:length")) / 1000,
            seekable: properties.get("CanSeek").and_then(|v| bool::try_from(v).ok()).unwrap_or(false),
            track: track.unwrap_or_default(),
        });
    }
    found.sort_by_key(|p| !p.playing);
    found
}

pub async fn command(bus_name: &str, method: &str) {
    if let Some(bus) = crate::bus::session().await {
        let _ = bus.call_method(Some(bus_name), PATH, Some(PLAYER), method, &()).await;
    }
}

impl App {
    async fn now_playing(&self) -> Option<Playing> {
        let list = players().await;
        let mut current = self.players.current.lock();
        let previous = current.as_ref().map(|p| p.bus.clone());
        let next = list.iter().find(|p| p.playing).or_else(|| list.iter().find(|p| Some(&p.bus) == previous.as_ref())).or(list.first()).cloned();
        *current = next.clone();
        next
    }

    async fn media_report(&self) -> Packet {
        let volume = crate::audio::level().await.map_or(0, |l| l.volume.min(100));
        let now = self.now_playing().await;
        let title = now.as_ref().map(|p| p.title.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Media on this computer".into());
        let now = now.unwrap_or_default();
        Packet::new(
            "kdeconnect.mpris",
            json!({
                "player": NAME, "title": title, "artist": now.artist, "album": now.album, "isPlaying": now.playing,
                "canPause": true, "canPlay": true, "canGoNext": true, "canGoPrevious": true,
                "canSeek": now.seekable && now.length > 0, "pos": now.position, "length": now.length,
                "volume": volume, "albumArtUrl": now.art,
            }),
        )
    }

    pub fn on_media_request(&self, link: &Arc<Link>, packet: Packet) {
        if let Some(requests) = self.players.requests.get() {
            let _ = requests.send((link.clone(), packet));
        }
    }

    async fn answer_media_request(self: &Arc<Self>, link: &Arc<Link>, packet: &Packet) {
        if packet.is("requestPlayerList") || packet.str("player") != Some(NAME) {
            let list = json!({ "playerList": [NAME], "supportAlbumArtPayload": true });
            return link.send(Packet::new("kdeconnect.mpris", list));
        }
        if let Some(url) = packet.str("albumArtUrl").map(str::to_owned) {
            // The phone fetches it in its own time.
            let (app, link) = (self.clone(), link.clone());
            tokio::spawn(async move { app.send_artwork(&link, &url).await });
            return;
        }
        if let Some(action) = packet.str("action") {
            if let Some(now) = self.now_playing().await {
                if matches!(action, "Play" | "Pause" | "PlayPause" | "Stop" | "Next" | "Previous") {
                    command(&now.bus, action).await;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            link.send(self.media_report().await);
        }
        if packet.has("SetPosition") {
            self.seek_player(packet.int("SetPosition", 0) * 1000, false).await;
        } else if packet.has("Seek") {
            self.seek_player(packet.int("Seek", 0), true).await;
        }
        if packet.has("setVolume") {
            crate::audio::set_volume(packet.int("setVolume", 0)).await;
        }
        if packet.is("requestNowPlaying") || packet.is("requestVolume") {
            link.send(self.media_report().await);
        }
    }

    /// Microseconds, as MPRIS counts.
    async fn seek_player(&self, target: i64, relative: bool) {
        let (Some(now), Some(bus)) = (self.now_playing().await, crate::bus::session().await) else { return };
        let _ = if relative {
            bus.call_method(Some(now.bus.as_str()), PATH, Some(PLAYER), "Seek", &(target,)).await
        } else {
            let Ok(track) = ObjectPath::try_from(now.track.as_str()) else { return };
            bus.call_method(Some(now.bus.as_str()), PATH, Some(PLAYER), "SetPosition", &(OwnedObjectPath::from(track), target)).await
        };
    }

    /// Sends the artwork the phone asked for, only if it's what is playing now:
    /// a request can't be used to read other files.
    async fn send_artwork(&self, link: &Arc<Link>, url: &str) {
        let current = self.players.current.lock().as_ref().map(|p| p.art.clone());
        let Some(path) = url.strip_prefix("file://").filter(|_| current.as_deref() == Some(url)).map(unescape) else { return };
        let Ok(meta) = tokio::fs::metadata(&path).await else { return };
        if !meta.is_file() || meta.len() == 0 || meta.len() > 16 * 1024 * 1024 {
            return;
        }
        let Ok((listener, port)) = crate::payload::listen().await else { return };
        let body = json!({ "player": NAME, "transferringAlbumArt": true, "albumArtUrl": url });
        link.send(Packet::new("kdeconnect.mpris", body).with_payload(port, meta.len() as i64));
        let _ = crate::payload::send(&self.tls, listener, &link.fingerprint, &path, meta.len() as i64, |_| {}).await;
    }

    /// Reports to connected phones whenever a player changes.
    pub fn start_players(self: &Arc<Self>) {
        // One at a time, so two quick presses arrive in order.
        let (sender, mut requests) = unbounded_channel::<(Arc<Link>, Packet)>();
        let _ = self.players.requests.set(sender);
        let app = self.clone();
        tokio::spawn(async move {
            while let Some((link, packet)) = requests.recv().await {
                app.answer_media_request(&link, &packet).await;
            }
        });
        let app = self.clone();
        tokio::spawn(async move {
            let Some(bus) = crate::bus::session().await else { return };
            let rule = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface("org.freedesktop.DBus.Properties")
                .and_then(|r| r.path(PATH))
                .map(|r| r.build());
            let Ok(rule) = rule else { return };
            let Ok(mut changes) = zbus::MessageStream::for_match_rule(rule, bus, Some(16)).await else { return };
            let mut last: Option<Playing> = None;
            while changes.next().await.is_some() {
                let links = app.state.lock().connected();
                if links.is_empty() {
                    continue;
                }
                // Players change several properties at once.
                tokio::time::sleep(Duration::from_millis(150)).await;
                while futures_util::FutureExt::now_or_never(changes.next()).flatten().is_some() {}
                let now = app.now_playing().await.map(|p| Playing { position: 0, ..p });
                if now != last {
                    last = now;
                    let packet = app.media_report().await;
                    for link in links {
                        link.send(packet.clone());
                    }
                }
            }
        });
    }
}

fn unescape(path: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let code = (bytes[index] == b'%').then(|| path.get(index + 1..index + 3)).flatten();
        match code.and_then(|c| u8::from_str_radix(c, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}
