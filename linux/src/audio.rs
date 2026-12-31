//! This computer's sound output, through PulseAudio or PipeWire's `pactl`.

use parking_lot::Mutex;
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::link::Link;
use crate::packet::Packet;
use crate::service::App;
use crate::util::output;

const SINK: &str = "@DEFAULT_SINK@";
/// The one output the phone sees: whichever is in use.
const NAME: &str = "default";

#[derive(Clone, PartialEq, Default, Debug)]
pub struct Level {
    pub volume: i64,
    pub muted: bool,
}

#[derive(Default)]
pub struct Audio {
    last: Mutex<Option<Level>>,
    requests: OnceLock<UnboundedSender<(Arc<Link>, Packet)>>,
}

pub async fn level() -> Option<Level> {
    let volume = output("pactl", &["get-sink-volume", SINK], 3).await?;
    let muted = output("pactl", &["get-sink-mute", SINK], 3).await?;
    Some(Level { volume: percent(&volume)?, muted: muted.contains("yes") })
}

fn percent(text: &str) -> Option<i64> {
    let end = text.find('%')?;
    let start = text[..end].rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
    text[start..end].parse().ok()
}

pub async fn set_volume(volume: i64) {
    output("pactl", &["set-sink-volume", SINK, &format!("{}%", volume.clamp(0, 100))], 3).await;
}

pub async fn set_muted(muted: bool) {
    output("pactl", &["set-sink-mute", SINK, if muted { "1" } else { "0" }], 3).await;
}

async fn description() -> Option<String> {
    let name = output("pactl", &["get-default-sink"], 3).await?;
    let sinks: Vec<Value> = serde_json::from_str(&output("pactl", &["-f", "json", "list", "sinks"], 3).await?).ok()?;
    let sink = sinks.iter().find(|s| s["name"] == name.trim())?;
    sink["description"].as_str().map(str::to_owned)
}

impl Audio {
    /// Android never asks for the list, so it's sent as soon as a phone connects.
    pub fn greet(&self, app: &Arc<App>, link: &Arc<Link>) {
        let (app, link) = (app.clone(), link.clone());
        tokio::spawn(async move { app.send_sinks(&link).await });
    }
}

impl App {
    async fn send_sinks(&self, link: &Link) {
        let Some(level) = level().await else { return };
        let name = description().await.unwrap_or_else(|| "Speakers".into());
        let sink = json!({ "name": NAME, "description": name, "volume": level.volume.min(100), "muted": level.muted, "maxVolume": 100, "enabled": true });
        *self.audio.last.lock() = Some(level);
        link.send(Packet::new("kdeconnect.systemvolume", json!({ "sinkList": [sink] })));
    }

    pub fn on_volume_request(&self, link: &Arc<Link>, packet: Packet) {
        if let Some(requests) = self.audio.requests.get() {
            let _ = requests.send((link.clone(), packet));
        }
    }

    /// Handles requests one at a time, so a slider's last position wins.
    fn answer_volume_requests(self: &Arc<Self>) {
        let (sender, mut requests) = unbounded_channel::<(Arc<Link>, Packet)>();
        let _ = self.audio.requests.set(sender);
        let app = self.clone();
        tokio::spawn(async move {
            let mut waiting = None;
            loop {
                let Some((link, packet)) = (match waiting.take() {
                    Some(next) => Some(next),
                    None => requests.recv().await,
                }) else {
                    return;
                };
                // Skip positions the slider has already left.
                waiting = requests.try_recv().ok();
                if packet.has("volume") && !packet.has("muted") && waiting.as_ref().is_some_and(|(_, next)| next.has("volume")) {
                    continue;
                }
                if packet.has("requestSinks") {
                    app.send_sinks(&link).await;
                } else if packet.str("name") == Some(NAME) {
                    if packet.has("volume") {
                        set_volume(packet.int("volume", 0)).await;
                    }
                    if packet.has("muted") {
                        set_muted(packet.is("muted")).await;
                    }
                }
            }
        });
    }

    /// Tells connected phones whenever the volume changes here, however it changed.
    pub fn start_audio(self: &Arc<Self>) {
        self.answer_volume_requests();
        let app = self.clone();
        tokio::spawn(async move {
            loop {
                let child = tokio::process::Command::new("pactl")
                    .arg("subscribe")
                    .env("LC_ALL", "C.UTF-8")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn();
                let mut child = match child {
                    Ok(child) => child,
                    Err(error) => return crate::log!("[Sound] pactl isn't available ({error}); install pulseaudio-utils for volume control"),
                };
                let Some(stdout) = child.stdout.take() else { return };
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !(line.contains("on sink #") || line.contains("on server")) || app.state.lock().links.is_empty() {
                        continue;
                    }
                    let now = level().await;
                    if now.is_none() || now == *app.audio.last.lock() {
                        continue;
                    }
                    let links = app.state.lock().connected();
                    if line.contains("on server") {
                        for link in links {
                            app.send_sinks(&link).await;
                        }
                    } else if let Some(level) = now {
                        let body = json!({ "name": NAME, "volume": level.volume.min(100), "muted": level.muted });
                        *app.audio.last.lock() = Some(level);
                        for link in links {
                            link.send(Packet::new("kdeconnect.systemvolume", body.clone()));
                        }
                    }
                }
                // The sound server restarted, or isn't up yet.
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_pactl() {
        assert_eq!(super::percent("Volume: front-left: 42593 /  65% / -11.23 dB,   front-right: 42593 /  65%"), Some(65));
        assert_eq!(super::percent("nothing"), None);
    }
}
