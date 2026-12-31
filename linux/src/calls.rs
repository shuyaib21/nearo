//! Calls on the phone, ringing this computer, and the presentation pointer.

use base64::Engine;
use futures_util::StreamExt;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::device::{Call, CallKind};
use crate::link::Link;
use crate::notify::{Context, Toast};
use crate::packet::Packet;
use crate::service::App;

#[derive(Clone)]
struct Card {
    device: String,
    body: Value,
}

#[derive(Default)]
pub struct Calls {
    card: Mutex<Option<Card>>,
    /// The device whose card was closed by hand; it stays closed for this call.
    dismissed: Mutex<Option<String>>,
    /// Raised to cancel a pending close when the call goes on.
    round: Mutex<u64>,
    /// Phones with a call ringing or under way.
    active: Mutex<HashSet<String>>,
    /// Players paused for a call, to resume afterwards.
    paused: Mutex<Vec<String>>,
    ringing: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    pointer: Mutex<(f64, f64, u64)>,
}

fn calls_file(device: &str) -> std::path::PathBuf {
    crate::paths::data().join("calls").join(format!("{device}.json"))
}

impl Calls {
    pub fn card(&self) -> Option<Value> {
        self.card.lock().as_ref().map(|c| c.body.clone())
    }

    pub fn disconnected(&self, app: &Arc<App>, device: &str) {
        app.call_ended(device);
    }
}

impl App {
    pub fn load_calls(&self, device: &str) {
        let mut state = self.state.lock();
        let known = state.device(device);
        if !std::mem::replace(&mut known.calls_loaded, true) {
            let saved = std::fs::read(calls_file(device)).ok().and_then(|b| serde_json::from_slice(&b).ok());
            known.calls.entries = saved.unwrap_or_default();
        }
    }

    fn save_calls(&self, device: &str) {
        let entries = self.state.lock().device(device).calls.entries.clone();
        let _ = crate::paths::write_private(&calls_file(device), &serde_json::to_vec(&entries).unwrap_or_default());
    }

    pub fn on_telephony(self: &Arc<Self>, link: &Arc<Link>, packet: &Packet) {
        let device = link.id().to_string();
        let event = packet.str("event").unwrap_or_default().to_string();
        let cancel = packet.is("isCancel");
        let number = packet.text("phoneNumber").map(str::to_owned);
        let given = packet.text("contactName").map(str::to_owned);
        let (changed, name, photo) = {
            let mut state = self.state.lock();
            let known = state.device(&device);
            let changed = known.calls.record(&event, cancel, number.as_deref(), given.as_deref(), &packet.id, crate::util::now());
            let contact = number.as_deref().and_then(|n| known.contacts.find(n));
            // Android repeats the number as the name when it doesn't know the caller.
            let name = given.filter(|n| Some(n) != number.as_ref()).or(contact.map(|c| c.name.clone()));
            let photo = packet.text("phoneThumbnail").and_then(crate::contacts::base64).or(contact.and_then(|c| c.photo.clone()));
            (changed, name, photo.and_then(|p| crate::images::icon(&p)))
        };
        if changed {
            self.save_calls(&device);
        }
        let key = format!("call-{device}-{event}");
        let is_call = matches!(event.as_str(), "ringing" | "talking");
        if cancel {
            self.notifier.dismiss(&key);
            if is_call {
                self.call_ended(&device);
            }
            return self.touch();
        }
        if is_call {
            self.call_started(&device);
        }
        let known_caller = name.is_some();
        let who = name.or_else(|| number.clone()).unwrap_or_else(|| "Unknown number".into());
        let under = number.filter(|_| known_caller).unwrap_or_default();
        if event == "missedCall" {
            self.close_card(&device);
        }
        if is_call && self.prefs.bool("callCard", true) && self.ui.get().is_some() {
            self.show_card(&device, link.name(), &event, &who, &under, photo.as_deref());
            return self.touch();
        }
        let context = Context::Call { device: device.clone() };
        let toast = match event.as_str() {
            "ringing" => Toast {
                actions: vec![("mute".into(), "Mute ringer".into())],
                urgent: true,
                ..Toast::new(key, format!("Incoming call from {who}"), under, context)
            },
            "talking" => Toast::new(key, format!("On a call with {who}"), under, context),
            "missedCall" => Toast::new(key, format!("Missed call from {who}"), under, context),
            "sms" => Toast::new(key, format!("Message from {who}"), packet.str("messageBody").unwrap_or_default(), Context::Plain),
            _ => return,
        };
        self.notifier.post(Toast { image: photo, ..toast });
        self.touch();
    }

    pub fn mute_ringer(&self, device: &str) {
        self.request(device, "kdeconnect.telephony.request_mute", json!({}));
        let changed = {
            let mut card = self.calls.card.lock();
            card.as_mut().filter(|c| c.device == device).map(|c| c.body["silenced"] = json!(true)).is_some()
        };
        if changed {
            self.draw_card();
        }
    }

    // MARK: The floating card

    fn show_card(&self, device: &str, device_name: &str, event: &str, name: &str, number: &str, photo: Option<&[u8]>) {
        *self.calls.round.lock() += 1;
        {
            let mut dismissed = self.calls.dismissed.lock();
            if dismissed.as_deref() == Some(device) {
                return;
            }
            *dismissed = None;
        }
        let mut card = self.calls.card.lock();
        let previous = card.as_ref().filter(|c| c.device == device && c.body["phase"] == event).map(|c| c.body.clone());
        let since = previous.as_ref().and_then(|p| p["since"].as_f64()).unwrap_or_else(crate::util::now);
        let silenced = previous.is_some_and(|p| p["silenced"] == true);
        let photo = photo.map(|p| format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(p)));
        *card = Some(Card {
            device: device.into(),
            body: json!({
                "device": device, "deviceName": device_name, "phase": event, "name": name, "number": number,
                "photo": photo, "since": since, "silenced": silenced, "reduceMotion": self.prefs.bool("reduceMotion", false),
            }),
        });
        drop(card);
        self.draw_card();
    }

    fn draw_card(&self) {
        if let Some(ui) = self.ui.get() {
            ui.call_card(self.calls.card().as_ref());
        }
    }

    pub fn dismiss_card(&self) {
        if let Some(card) = self.calls.card.lock().take() {
            *self.calls.dismissed.lock() = Some(card.device);
        }
        self.draw_card();
    }

    fn close_card(&self, device: &str) {
        let mut card = self.calls.card.lock();
        if card.as_ref().is_some_and(|c| c.device == device) {
            *card = None;
            drop(card);
            self.draw_card();
        }
    }

    // MARK: Pausing media

    fn call_started(self: &Arc<Self>, device: &str) {
        self.calls.active.lock().insert(device.into());
        if !self.prefs.bool("pauseCalls", true) || !self.calls.paused.lock().is_empty() {
            return;
        }
        let app = self.clone();
        tokio::spawn(async move {
            for player in crate::mpris::players().await.into_iter().filter(|p| p.playing) {
                crate::mpris::command(&player.bus, "Pause").await;
                app.calls.paused.lock().push(player.bus);
            }
        });
    }

    /// Ringing ends just before "talking" arrives, so nothing closes or resumes
    /// for a couple of seconds.
    fn call_ended(self: &Arc<Self>, device: &str) {
        self.calls.active.lock().remove(device);
        let round = {
            let mut round = self.calls.round.lock();
            *round += 1;
            *round
        };
        let (app, device) = (self.clone(), device.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if app.calls.active.lock().contains(&device) {
                return;
            }
            if *app.calls.round.lock() == round {
                app.close_card(&device);
                *app.calls.dismissed.lock() = None;
            }
            if app.calls.active.lock().is_empty() {
                let paused = std::mem::take(&mut *app.calls.paused.lock());
                for player in paused {
                    crate::mpris::command(&player, "Play").await;
                }
            }
        });
    }

    // MARK: Finding this computer

    /// Rings until stopped here, asked again from the phone, or a minute passes.
    pub fn toggle_ring(self: &Arc<Self>, from: &str) {
        let mut ringing = self.calls.ringing.lock();
        if ringing.take().is_some() {
            return;
        }
        let (sender, mut stop) = tokio::sync::oneshot::channel();
        *ringing = Some(sender);
        drop(ringing);
        crate::log!("[Ring] {from} is ringing this computer");
        if let Some(ui) = self.ui.get() {
            ui.ringing(Some(from));
        }
        let app = self.clone();
        tokio::spawn(async move {
            let before = crate::audio::level().await;
            crate::audio::set_muted(false).await;
            crate::audio::set_volume(100).await;
            let tone = crate::paths::cache().join("ring.wav");
            let _ = crate::paths::write_private(&tone, &ringtone());
            let play = async {
                loop {
                    let run = tokio::process::Command::new("paplay").arg(&tone).stderr(std::process::Stdio::null()).kill_on_drop(true).status().await;
                    if !run.is_ok_and(|s| s.success()) {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            };
            tokio::select! {
                _ = &mut stop => {}
                _ = tokio::time::timeout(Duration::from_secs(60), play) => {}
            }
            app.calls.ringing.lock().take();
            if let Some(level) = before {
                crate::audio::set_volume(level.volume).await;
                crate::audio::set_muted(level.muted).await;
            }
            if let Some(ui) = app.ui.get() {
                ui.ringing(None);
            }
        });
    }

    pub fn stop_ring(&self) {
        self.calls.ringing.lock().take();
    }

    // MARK: Presentation pointer

    pub fn on_presenter(self: &Arc<Self>, packet: &Packet) {
        if packet.is("stop") {
            return self.presenter_hide();
        }
        // The phone sends both in fractions of the screen's width.
        let ratio = self.ui.get().map_or(1.0, |ui| ui.screen_ratio());
        let (dx, dy) = (packet.number("dx"), packet.number("dy") * ratio);
        self.point(|x, y| (x + dx, y + dy));
    }

    /// Moves the red dot; it disappears half a second after the last move.
    pub fn point(self: &Arc<Self>, step: impl FnOnce(f64, f64) -> (f64, f64)) {
        let (x, y, round) = {
            let mut pointer = self.calls.pointer.lock();
            if pointer.2 == 0 {
                (pointer.0, pointer.1) = (0.5, 0.5);
            }
            let (x, y) = step(pointer.0, pointer.1);
            *pointer = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), pointer.2 + 1);
            *pointer
        };
        crate::pointer::show(Some((x, y)));
        let app = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            if app.calls.pointer.lock().2 == round {
                crate::pointer::show(None);
            }
        });
    }

    pub fn presenter_hide(&self) {
        *self.calls.pointer.lock() = (0.5, 0.5, 0);
        crate::pointer::show(None);
    }

    // MARK: Earlier calls

    /// Reads the phone's call list over Bluetooth, as cars do.
    pub fn sync_calls(self: &Arc<Self>, device: &str, automatic: bool) {
        let name = {
            let mut state = self.state.lock();
            let Some(name) = state.trusted.get(device).map(|p| p.name.clone()) else { return };
            let known = state.device(device);
            if known.syncing_calls || (automatic && known.call_message.is_some()) {
                return;
            }
            known.syncing_calls = true;
            known.call_message = None;
            name
        };
        self.touch();
        let (app, device) = (self.clone(), device.to_string());
        tokio::spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(90), phone_calls(&name)).await;
            let result = result.unwrap_or_else(|_| Err("The phone didn’t answer over Bluetooth.".into()));
            {
                let mut state = app.state.lock();
                if !state.trusted.contains_key(&device) {
                    return;
                }
                let known = state.device(&device);
                known.syncing_calls = false;
                known.call_message = Some(match result {
                    Ok(calls) if calls.is_empty() => "The phone shared an empty call history.".into(),
                    Ok(calls) => {
                        known.calls.merge(calls);
                        "Synced from the phone over Bluetooth.".into()
                    }
                    Err(error) => error,
                });
            }
            app.save_calls(&device);
            app.touch();
        });
    }
}

type Properties = HashMap<String, OwnedValue>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, Properties>>;

/// The Bluetooth address of the paired phone with this name.
async fn bluetooth_address(name: &str) -> Result<String, String> {
    let off = |_| "Bluetooth isn’t available on this computer.".to_string();
    let bus = zbus::Connection::system().await.map_err(off)?;
    let reply = bus
        .call_method(Some("org.bluez"), "/", Some("org.freedesktop.DBus.ObjectManager"), "GetManagedObjects", &())
        .await
        .map_err(off)?;
    let objects: Objects = reply.body().deserialize().map_err(off)?;
    let text = |p: &Properties, key: &str| p.get(key).and_then(|v| <&str>::try_from(v).ok()).unwrap_or_default().to_string();
    objects
        .values()
        .filter_map(|interfaces| interfaces.get("org.bluez.Device1"))
        .filter(|p| p.get("Paired").and_then(|v| bool::try_from(v).ok()).unwrap_or(false))
        .find(|p| text(p, "Alias") == name || text(p, "Name") == name)
        .map(|p| text(p, "Address"))
        .ok_or_else(|| format!("To see earlier calls, pair “{name}” with this computer in Bluetooth settings and allow it to share contacts and call history."))
}

/// Downloads the combined call history through BlueZ's phonebook client.
async fn phone_calls(name: &str) -> Result<Vec<Call>, String> {
    const OBEX: &str = "org.bluez.obex";
    let address = bluetooth_address(name).await?;
    let bus = crate::bus::session().await.ok_or("No desktop session.")?;
    let refused = |error: zbus::Error| match error {
        zbus::Error::MethodError(kind, _, _) if kind.contains("ServiceUnknown") => {
            "Reading call history needs bluez-obexd. Install it with: sudo apt install bluez-obexd".to_string()
        }
        _ => format!("“{name}” didn’t share its call history. Allow contact and call history sharing for this computer in the phone’s Bluetooth settings."),
    };
    let client = zbus::Proxy::new(bus, OBEX, "/org/bluez/obex", "org.bluez.obex.Client1").await.map_err(refused)?;
    let target: HashMap<&str, zbus::zvariant::Value> = HashMap::from([("Target", "PBAP".into())]);
    let session: OwnedObjectPath = client.call("CreateSession", &(address, target)).await.map_err(refused)?;
    let fetch = async {
        let book = zbus::Proxy::new(bus, OBEX, session.clone(), "org.bluez.obex.PhonebookAccess1").await?;
        book.call::<_, _, ()>("Select", &("int", "cch")).await?;
        // Subscribed before the transfer starts, so its end can't be missed.
        let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).interface("org.freedesktop.DBus.Properties")?.member("PropertiesChanged")?.sender(OBEX)?.build();
        let mut changes = zbus::MessageStream::for_match_rule(rule, bus, Some(64)).await?;
        let format: HashMap<&str, zbus::zvariant::Value> = HashMap::from([("Format", "vcard30".into())]);
        let (transfer, properties): (OwnedObjectPath, Properties) = book.call("PullAll", &("", format)).await?;
        let transfer = zbus::proxy::Builder::<zbus::Proxy>::new(bus)
            .destination(OBEX)?
            .path(transfer)?
            .interface("org.bluez.obex.Transfer1")?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        loop {
            // The object disappears once the transfer is over.
            match transfer.get_property::<String>("Status").await.as_deref() {
                Ok("complete") | Err(_) => break,
                Ok("error") => return Err(zbus::Error::Failure("the transfer failed".into())),
                _ => {}
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), changes.next()).await;
        }
        let file: String = properties.get("Filename").and_then(|v| <&str>::try_from(v).ok()).unwrap_or_default().into();
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        Ok(text)
    };
    let result = fetch.await.map_err(refused);
    let _: Result<(), _> = client.call("RemoveSession", &(session,)).await;
    Ok(history(&result?))
}

fn history(text: &str) -> Vec<Call> {
    let cards = text.split("END:VCARD").filter(|c| c.contains("BEGIN:VCARD"));
    cards
        .filter_map(|card| {
            let card = crate::contacts::parse(card);
            let (kind, stamp) = card.call?;
            let local = chrono::NaiveDateTime::parse_from_str(stamp.trim_end_matches('Z'), "%Y%m%dT%H%M%S").ok()?;
            let date = if stamp.ends_with('Z') { local.and_utc().timestamp() } else { local.and_local_timezone(chrono::Local).earliest()?.timestamp() };
            let number = card.contact.numbers.first().cloned();
            Some(Call {
                date: date as f64,
                kind: match kind.as_str() {
                    "MISSED" => CallKind::Missed,
                    "DIALED" => CallKind::Outgoing,
                    _ => CallKind::Incoming,
                },
                name: Some(card.contact.name).filter(|n| !n.is_empty() && Some(n) != number.as_ref()),
                number,
                from_phone: true,
            })
        })
        .collect()
}

/// Two seconds of a two-tone ring, as a WAV file.
fn ringtone() -> Vec<u8> {
    const RATE: u32 = 22_050;
    let samples: Vec<u8> = (0..RATE * 2)
        .flat_map(|index| {
            let time = f64::from(index) / f64::from(RATE);
            let beat = time % 1.0;
            let pitch = if (beat * 8.0) as i32 % 2 == 0 { 880.0 } else { 1174.7 };
            let level = if beat < 0.75 { 0.6 * (1.0 - (beat * 8.0).fract() * 0.4) } else { 0.0 };
            let wave = (time * pitch * std::f64::consts::TAU).sin() + 0.3 * (time * pitch * 2.0 * std::f64::consts::TAU).sin();
            ((wave * level * 0.7 * 32_767.0) as i16).to_le_bytes()
        })
        .collect();
    let mut wav = Vec::with_capacity(samples.len() + 44);
    wav.extend(b"RIFF");
    wav.extend((36 + samples.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(RATE.to_le_bytes());
    wav.extend((RATE * 2).to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend((samples.len() as u32).to_le_bytes());
    wav.extend(samples);
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_phones_call_list() {
        let calls = history("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Mira Sen\r\nTEL:+8801700000000\r\nX-IRMC-CALL-DATETIME;TYPE=DIALED:20261220T101500Z\r\nEND:VCARD\r\nBEGIN:VCARD\r\nFN:x\r\nEND:VCARD\r\n");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].kind, CallKind::Outgoing);
        assert_eq!(calls[0].date, 1_797_761_700.0);
    }
}
