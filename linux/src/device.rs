//! What Nearo knows about each device.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use crate::contacts::ContactBook;
use crate::packet::integer;

/// A device the user paired with, and the certificate it must keep presenting.
#[derive(Clone, Serialize, Deserialize)]
pub struct Paired {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub fingerprint: String,
    pub paired: f64,
    pub last_seen: Option<f64>,
    pub clipboard: bool,
    pub notifications: bool,
}

#[derive(Clone)]
pub struct Notice {
    pub id: String,
    pub app: String,
    pub title: String,
    pub text: String,
    pub date: f64,
    pub reply_id: Option<String>,
    pub dismissable: bool,
    pub code: Option<String>,
    pub image: Option<Vec<u8>>,
}

#[derive(Clone)]
pub struct Message {
    pub body: String,
    pub addresses: Vec<String>,
    pub date: f64,
    /// 1 received, 2 sent.
    pub kind: i64,
    pub thread: i64,
    pub read: bool,
    pub sim: Option<i64>,
    pub attachments: usize,
}

impl Message {
    pub fn outgoing(&self) -> bool {
        self.kind == 2
    }

    pub fn from(raw: &Map<String, Value>) -> Self {
        let int = |key: &str| raw.get(key).and_then(integer);
        let addresses = raw.get("addresses").and_then(Value::as_array);
        let read = match raw.get("read") {
            Some(Value::Bool(read)) => *read,
            Some(value) => integer(value).is_none_or(|n| n != 0),
            None => true,
        };
        Self {
            body: raw.get("body").and_then(Value::as_str).unwrap_or_default().into(),
            addresses: addresses
                .map(|list| list.iter().filter_map(|a| a["address"].as_str().map(str::to_owned)).collect())
                .unwrap_or_default(),
            date: int("date").filter(|d| *d > 0).map(|d| d as f64 / 1000.0).unwrap_or_else(crate::util::now),
            kind: int("type").unwrap_or(1),
            thread: int("thread_id").unwrap_or(0),
            read,
            // Phones that can't tell report 0 or -1, which isn't a real SIM.
            sim: int("sub_id").filter(|id| *id > 0),
            attachments: raw.get("attachments").and_then(Value::as_array).map_or(0, Vec::len),
        }
    }
}

#[derive(Clone, Default)]
pub struct Thread {
    pub id: i64,
    pub addresses: Vec<String>,
    pub messages: Vec<Message>,
}

impl Thread {
    pub fn add(&mut self, message: Message) {
        if self.addresses.is_empty() {
            self.addresses = message.addresses.clone();
        }
        let known = self
            .messages
            .iter()
            .any(|m| m.kind == message.kind && (m.date - message.date).abs() < 2.0 && m.body == message.body);
        if !known {
            let position = self.messages.partition_point(|m| m.date <= message.date);
            self.messages.insert(position, message);
        }
    }

    pub fn last_date(&self) -> f64 {
        self.messages.last().map_or(0.0, |m| m.date)
    }
}

#[derive(Clone, Default)]
pub struct Media {
    pub player: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub playing: bool,
    pub volume: i64,
    pub length: i64,
    pub position: i64,
    pub can_seek: bool,
    reported: f64,
}

impl Media {
    /// Where playback is now, in milliseconds.
    pub fn position_now(&self) -> i64 {
        let elapsed = if self.playing && self.reported > 0.0 { ((crate::util::now() - self.reported) * 1000.0) as i64 } else { 0 };
        (self.position + elapsed).clamp(0, self.length.max(0))
    }

    pub fn set_position(&mut self, position: i64) {
        self.position = position;
        self.reported = crate::util::now();
    }
}

#[derive(Clone)]
pub struct Sink {
    pub name: String,
    pub volume: i64,
    pub max: i64,
    pub enabled: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub enum TransferStatus {
    Active,
    Done,
    Failed(String),
}

#[derive(Clone)]
pub struct Transfer {
    pub id: String,
    pub device: String,
    pub name: String,
    pub total: i64,
    pub moved: i64,
    pub incoming: bool,
    pub status: TransferStatus,
    pub path: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CallKind {
    Incoming,
    Outgoing,
    Answered,
    Missed,
    Connected,
}

impl CallKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Incoming => "Incoming call",
            Self::Outgoing => "Outgoing call",
            Self::Answered => "Answered call",
            Self::Missed => "Missed call",
            Self::Connected => "Connected call",
        }
    }
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Call {
    pub date: f64,
    pub kind: CallKind,
    pub number: Option<String>,
    pub name: Option<String>,
    #[serde(default)]
    pub from_phone: bool,
}

/// Calls per device. KDE Connect only reports state changes, without a call
/// ID, so consecutive events are folded into one entry.
#[derive(Default)]
pub struct CallLog {
    pub entries: Vec<Call>,
    /// The latest event of the call in progress, and when it was cancelled.
    active: Option<(String, Option<f64>)>,
    last_missed: Option<Value>,
}

impl CallLog {
    const LIMIT: usize = 200;

    pub fn record(&mut self, event: &str, cancel: bool, number: Option<&str>, name: Option<&str>, packet: &Value, at: f64) -> bool {
        if !matches!(event, "ringing" | "talking" | "missedCall") {
            return false;
        }
        let current = self.entries.first().filter(|_| self.active.is_some());
        let same_caller = match (number, current.and_then(|c| c.number.as_deref())) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        if cancel {
            if let Some((active, cancelled)) = self.active.as_mut().filter(|a| same_caller && a.0 == event) {
                // Some phones cancel the ring just before reporting its outcome.
                if active == "ringing" {
                    *cancelled = Some(at);
                } else {
                    self.active = None;
                }
            }
            return false;
        }
        if event == "missedCall" && self.last_missed.as_ref() == Some(packet) {
            return false;
        }
        self.last_missed = (event == "missedCall").then(|| packet.clone());

        let continues = same_caller
            && match &self.active {
                Some((active, None)) if active == "ringing" => true,
                Some((active, Some(cancelled))) if active == "ringing" => event != "ringing" && at - cancelled <= 5.0,
                Some((active, _)) => active == "talking" && event == "talking",
                None => false,
            };
        let kind = match event {
            "ringing" => CallKind::Incoming,
            "missedCall" => CallKind::Missed,
            // "talking" on its own carries no direction.
            _ if continues && self.entries[0].kind != CallKind::Connected => CallKind::Answered,
            _ => CallKind::Connected,
        };
        if continues {
            let entry = &mut self.entries[0];
            entry.kind = kind;
            if name.is_some() && (name != number || entry.name.is_none()) {
                entry.name = name.map(str::to_owned);
            }
            if number.is_some() {
                entry.number = number.map(str::to_owned);
            }
        } else {
            let entry = Call { date: at, kind, number: number.map(str::to_owned), name: name.map(str::to_owned), from_phone: false };
            self.entries.insert(0, entry);
            self.entries.truncate(Self::LIMIT);
        }
        self.active = (event != "missedCall").then(|| (event.to_string(), None));
        true
    }

    pub fn interrupted(&mut self) {
        self.active = None;
        self.last_missed = None;
    }

    /// Adds the phone's own call list. Calls already seen live are matched by
    /// number and time, so each appears once.
    pub fn merge(&mut self, phone: Vec<Call>) {
        let same_number = |a: &Option<String>, b: &Option<String>| {
            let key = |n: &Option<String>| n.as_deref().and_then(crate::contacts::number_key);
            a == b || (key(a).is_some() && key(a) == key(b))
        };
        let mut rest: Vec<Call> = std::mem::take(&mut self.entries).into_iter().filter(|c| !c.from_phone).collect();
        let mut merged = Vec::new();
        for mut call in phone {
            let matching = rest.iter().position(|live| {
                (live.date - call.date).abs() <= 5.0
                    && same_number(&live.number, &call.number)
                    && (live.kind == call.kind || matches!(live.kind, CallKind::Incoming | CallKind::Connected | CallKind::Answered))
            });
            if let Some(index) = matching {
                let live = rest.remove(index);
                call.name = call.name.or(live.name);
            }
            call.from_phone = true;
            merged.push(call);
        }
        merged.extend(rest);
        merged.sort_by(|a, b| b.date.total_cmp(&a.date));
        merged.truncate(Self::LIMIT);
        self.entries = merged;
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Photo {
    /// The path relative to the phone's storage.
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    pub size: i64,
    pub modified: f64,
    pub folder: String,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub enum DriveState {
    #[default]
    Idle,
    Mounting,
    Mounted,
    Ejected,
    Failed(String),
}

/// Live state for one device. Contacts, calls and photos outlive a connection.
#[derive(Default)]
pub struct Device {
    pub battery: Option<i64>,
    pub charging: bool,
    /// Network type and strength per SIM, by Android's subscription ID.
    pub sims: BTreeMap<i64, (String, i64)>,
    pub notices: Vec<Notice>,
    pub threads: HashMap<i64, Thread>,
    pub contacts: ContactBook,
    pub contacts_loaded: bool,
    pub media: Option<Media>,
    pub players: Vec<String>,
    pub sinks: Vec<Sink>,
    pub calls: CallLog,
    pub calls_loaded: bool,
    pub syncing_calls: bool,
    pub call_message: Option<String>,
    pub photos: Vec<Photo>,
    pub photos_loaded: bool,
    pub loading_photos: bool,
    pub drive: DriveState,
    /// Where each shared storage volume is mounted, the main one first.
    pub mounts: Vec<PathBuf>,
    pub wallpaper: Option<(String, Vec<u8>)>,
    pub awaiting_pair: bool,
}

impl Device {
    /// Everything that describes the connection rather than the phone.
    pub fn disconnected(&mut self) {
        self.battery = None;
        self.charging = false;
        self.sims.clear();
        self.notices.clear();
        self.media = None;
        self.players.clear();
        self.sinks.clear();
        self.calls.interrupted();
        self.awaiting_pair = false;
    }

    /// The network type of the SIM with the best signal.
    pub fn network(&self) -> &str {
        self.sims.values().max_by_key(|s| s.1).map_or("", |s| s.0.as_str())
    }

    pub fn threads_by_date(&self) -> Vec<&Thread> {
        let mut threads: Vec<&Thread> = self.threads.values().collect();
        threads.sort_by(|a, b| b.last_date().total_cmp(&a.last_date()));
        threads
    }

    pub fn thread_title(&self, thread: &Thread) -> String {
        if thread.addresses.is_empty() {
            return format!("Conversation {}", thread.id);
        }
        let name = |a: &String| self.contacts.find(a).map_or_else(|| a.clone(), |c| c.name.clone());
        thread.addresses.iter().map(name).collect::<Vec<_>>().join(", ")
    }

    /// The SIM to offer: the one the thread last used, else the last one sent from.
    pub fn default_sim(&self, thread: &Thread) -> Option<i64> {
        let used = |m: &&Message| m.sim.is_some_and(|id| self.sims.contains_key(&id));
        let latest_sent = || {
            let sent = self.threads.values().flat_map(|t| &t.messages).filter(|m| m.outgoing()).filter(used);
            sent.max_by(|a, b| a.date.total_cmp(&b.date))
        };
        let message = thread.messages.iter().rev().find(used).or_else(latest_sent);
        message.and_then(|m| m.sim).or_else(|| self.sims.keys().next().copied())
    }

    pub fn volume(&self) -> Option<f64> {
        if !self.players.is_empty() {
            return Some(self.media.as_ref().map_or(0, |m| m.volume) as f64 / 100.0);
        }
        let sink = self.sinks.iter().find(|s| s.enabled).or(self.sinks.first())?;
        Some(if sink.max > 0 { sink.volume as f64 / sink.max as f64 } else { 0.0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn log(events: &[(&str, bool, f64)]) -> Vec<CallKind> {
        let mut log = CallLog::default();
        for (index, (event, cancel, at)) in events.iter().enumerate() {
            log.record(event, *cancel, Some("+8801700000000"), None, &json!(index), *at);
        }
        log.entries.iter().map(|c| c.kind).collect()
    }

    #[test]
    fn one_call_is_one_entry() {
        assert_eq!(log(&[("ringing", false, 0.0), ("ringing", true, 8.0), ("talking", false, 8.2), ("talking", true, 60.0)]), [CallKind::Answered]);
        assert_eq!(log(&[("ringing", false, 0.0), ("ringing", true, 20.0), ("missedCall", false, 20.5)]), [CallKind::Missed]);
        assert_eq!(log(&[("talking", false, 0.0)]), [CallKind::Connected]);
        assert_eq!(log(&[("ringing", false, 0.0), ("ringing", true, 9.0), ("ringing", false, 60.0)]), [CallKind::Incoming, CallKind::Incoming]);
    }

    #[test]
    fn the_phones_list_replaces_what_was_seen_live() {
        let mut log = CallLog::default();
        log.record("missedCall", false, Some("01700000000"), Some("Mira"), &json!(1), 1000.4);
        let phone = Call { date: 1000.0, kind: CallKind::Missed, number: Some("+8801700000000".into()), name: None, from_phone: true };
        log.merge(vec![phone.clone()]);
        log.merge(vec![phone]);
        assert_eq!(log.entries.len(), 1);
    }

    #[test]
    fn a_message_synced_twice_shows_once() {
        let raw = json!({ "body": "Hi", "addresses": [{ "address": "1" }], "date": 1_700_000_000_000i64, "type": 1, "thread_id": 7, "read": 0, "sub_id": -1 });
        let message = Message::from(raw.as_object().unwrap());
        assert_eq!((message.thread, message.read, message.sim), (7, false, None));
        let mut thread = Thread::default();
        thread.add(message.clone());
        thread.add(message);
        assert_eq!(thread.messages.len(), 1);
    }
}
