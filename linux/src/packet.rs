//! KDE Connect network packets: one JSON object per line.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const PROTOCOL_VERSION: i64 = 8;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Packet {
    #[serde(default)]
    pub id: Value,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub body: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_size: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_transfer_info: Option<Map<String, Value>>,
}

impl Packet {
    pub fn new(kind: &str, body: Value) -> Self {
        let body = match body {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        Self { id: json!(crate::util::now_ms()), kind: kind.into(), body, payload_size: None, payload_transfer_info: None }
    }

    pub fn with_payload(mut self, port: u16, size: i64) -> Self {
        self.payload_size = Some(size);
        self.payload_transfer_info = json!({ "port": port }).as_object().cloned();
        self
    }

    pub fn wire(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(self).unwrap_or_default();
        bytes.push(b'\n');
        bytes
    }

    pub fn has(&self, key: &str) -> bool {
        self.body.contains_key(key)
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        self.body.get(key)?.as_str()
    }

    /// A string that isn't empty.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.str(key).filter(|s| !s.is_empty())
    }

    /// Some peers send booleans as "true" and "false".
    pub fn bool(&self, key: &str, default: bool) -> bool {
        match self.body.get(key) {
            Some(Value::Bool(value)) => *value,
            Some(Value::String(value)) if value.eq_ignore_ascii_case("true") => true,
            Some(Value::String(value)) if value.eq_ignore_ascii_case("false") => false,
            _ => default,
        }
    }

    pub fn is(&self, key: &str) -> bool {
        self.bool(key, false)
    }

    pub fn int(&self, key: &str, default: i64) -> i64 {
        self.body.get(key).and_then(integer).unwrap_or(default)
    }

    pub fn number(&self, key: &str) -> f64 {
        self.body.get(key).and_then(Value::as_f64).filter(|n| n.is_finite()).unwrap_or(0.0)
    }

    pub fn strings(&self, key: &str) -> Vec<String> {
        let list = self.body.get(key).and_then(Value::as_array);
        list.map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    }

    /// An array of objects. Some peers send the array as a JSON string.
    pub fn objects(&self, key: &str) -> Vec<Map<String, Value>> {
        let parsed;
        let list = match self.body.get(key) {
            Some(Value::Array(list)) => list,
            Some(Value::String(text)) => match serde_json::from_str::<Vec<Value>>(text) {
                Ok(list) => {
                    parsed = list;
                    &parsed
                }
                Err(_) => return Vec::new(),
            },
            _ => return Vec::new(),
        };
        list.iter().filter_map(|v| v.as_object().cloned()).collect()
    }

    /// The payload's port, when the packet announces one.
    pub fn payload_port(&self) -> Option<u16> {
        let port = self.payload_transfer_info.as_ref()?.get("port")?;
        integer(port).or_else(|| port.as_str()?.parse().ok()).and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0)
    }
}

pub fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
}

/// Who a device says it is.
#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub incoming: Vec<String>,
    pub tcp_port: Option<u16>,
}

impl DeviceInfo {
    pub fn from(packet: &Packet) -> Option<Self> {
        let id = packet.str("deviceId")?;
        if packet.kind != "kdeconnect.identity" || !valid_id(id) {
            return None;
        }
        let kind = match packet.str("deviceType").unwrap_or("").to_lowercase().as_str() {
            "smartphone" | "phone" => "phone",
            "tablet" => "tablet",
            "laptop" => "laptop",
            "desktop" => "desktop",
            "tv" => "tv",
            _ => "unknown",
        };
        let name: String = packet.text("deviceName").unwrap_or("Unknown device").chars().filter(|c| !c.is_control()).take(64).collect();
        Some(Self {
            id: id.into(),
            name,
            kind: kind.into(),
            incoming: packet.strings("incomingCapabilities"),
            tcp_port: u16::try_from(packet.int("tcpPort", 0)).ok().filter(|p| *p >= 1024),
        })
    }

    pub fn accepts(&self, kind: &str) -> bool {
        self.incoming.iter().any(|c| c == kind)
    }
}

/// Device IDs become file names here, so anything unusual is refused outright.
pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Packet types this app handles. A peer only sends a type listed here.
pub const INCOMING: &[&str] = &[
    "kdeconnect.ping",
    "kdeconnect.notification",
    "kdeconnect.notification.request",
    "kdeconnect.notification.reply",
    "kdeconnect.clipboard",
    "kdeconnect.clipboard.connect",
    "kdeconnect.battery",
    "kdeconnect.mpris",
    "kdeconnect.mpris.request",
    "kdeconnect.systemvolume",
    "kdeconnect.systemvolume.request",
    "kdeconnect.lock",
    "kdeconnect.connectivity_report",
    "kdeconnect.telephony",
    "kdeconnect.share.request",
    "kdeconnect.share.request.update",
    "kdeconnect.mousepad.request",
    "kdeconnect.presenter",
    "kdeconnect.sms.messages",
    "kdeconnect.contacts.response_uids_timestamps",
    "kdeconnect.contacts.response_vcards",
    "kdeconnect.sftp",
    "kdeconnect.runcommand.request",
    "kdeconnect.findmyphone.request",
];

/// Packet types this app sends.
pub const OUTGOING: &[&str] = &[
    "kdeconnect.ping",
    "kdeconnect.notification",
    "kdeconnect.notification.request",
    "kdeconnect.notification.reply",
    "kdeconnect.clipboard",
    "kdeconnect.clipboard.connect",
    "kdeconnect.battery",
    "kdeconnect.mpris.request",
    "kdeconnect.mpris",
    "kdeconnect.findmyphone.request",
    "kdeconnect.systemvolume.request",
    "kdeconnect.systemvolume",
    "kdeconnect.lock.request",
    "kdeconnect.share.request",
    "kdeconnect.mousepad.request",
    "kdeconnect.mousepad.keyboardstate",
    "kdeconnect.mousepad.echo",
    "kdeconnect.sms.request",
    "kdeconnect.sftp.request",
    "kdeconnect.sms.request_conversations",
    "kdeconnect.sms.request_conversation",
    "kdeconnect.contacts.request_all_uids_timestamps",
    "kdeconnect.contacts.request_vcards_by_uid",
    "kdeconnect.telephony.request_mute",
    "kdeconnect.runcommand",
    "kdeconnect.runcommand.output",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_loose_peers() {
        let packet: Packet = serde_json::from_str(
            r#"{"id":"17","type":"kdeconnect.telephony","body":{"isCancel":"true","n":3.0},"payloadSize":4,"payloadTransferInfo":{"port":"1740"}}"#,
        )
        .unwrap();
        assert!(packet.is("isCancel"));
        assert_eq!(packet.int("n", 0), 3);
        assert_eq!(packet.payload_port(), Some(1740));
    }

    #[test]
    fn refuses_ids_that_could_escape_a_folder() {
        assert!(valid_id("a4bcabf0_7456-409a"));
        assert!(!valid_id("../../etc"));
        assert!(!valid_id(""));
    }
}
