//! `nearo widget-status --json`: device status for scripts and desktop
//! widgets, read from the latest snapshot without contacting the app.

use serde_json::{json, Value};

use crate::service::App;

fn file() -> std::path::PathBuf {
    crate::paths::cache().join("status.json")
}

pub fn write(app: &App) {
    let snapshot = {
        let mut state = app.state.lock();
        let primary = state.primary().map(|l| l.id().to_string()).or(state.selected.clone());
        let mut paired: Vec<(String, String)> = state.trusted.values().map(|p| (p.id.clone(), p.name.clone())).collect();
        paired.sort_by_key(|p| p.1.to_lowercase());
        let devices: Vec<Value> = paired
            .into_iter()
            .map(|(id, name)| {
                let connected = state.link(&id).is_some();
                let device = state.device(&id);
                json!({ "id": id, "name": name, "connected": connected, "batteryPercent": device.battery, "charging": device.charging })
            })
            .collect();
        json!({ "pid": std::process::id(), "primaryDeviceId": primary, "devices": devices })
    };
    let bytes = snapshot.to_string();
    // Rewritten only when something in it changed.
    if std::fs::read_to_string(file()).ok().as_deref() != Some(&bytes) {
        let _ = crate::paths::write_private(&file(), bytes.as_bytes());
    }
}

/// The public version 1 response, the same as the Mac helper's.
pub fn report() -> Value {
    let snapshot: Value = std::fs::read(file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let running = snapshot["pid"].as_u64().is_some_and(|pid| {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name.trim() == "nearo")
    });
    public(&snapshot, running)
}

fn public(snapshot: &Value, running: bool) -> Value {
    let devices = snapshot["devices"].as_array().cloned().unwrap_or_default();
    let list: Vec<Value> = devices
        .iter()
        .map(|d| {
            let connected = running && d["connected"] == true;
            let mut device = json!({ "id": d["id"], "name": d["name"], "connected": connected, "charging": connected && d["charging"] == true });
            if connected && d["batteryPercent"].is_i64() {
                device["batteryPercent"] = d["batteryPercent"].clone();
            }
            device
        })
        .collect();
    let mut response = json!({ "version": 1, "devices": list });
    if snapshot["primaryDeviceId"].is_string() {
        response["primaryDeviceId"] = snapshot["primaryDeviceId"].clone();
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_are_offline_once_nearo_quits() {
        let snapshot = json!({ "primaryDeviceId": "a", "devices": [{ "id": "a", "name": "Pixel", "connected": true, "batteryPercent": 68, "charging": true }] });
        assert_eq!(public(&snapshot, true)["devices"][0]["batteryPercent"], 68);
        let quit = public(&snapshot, false);
        assert_eq!(quit["devices"][0], json!({ "id": "a", "name": "Pixel", "connected": false, "charging": false }));
        assert_eq!(public(&Value::Null, false), json!({ "version": 1, "devices": [] }));
    }
}
