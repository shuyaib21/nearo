//! Settings, kept as one JSON file in `~/.config/nearo/settings.json`.

use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::path::PathBuf;

pub struct Prefs {
    file: PathBuf,
    values: Mutex<Map<String, Value>>,
}

impl Prefs {
    pub fn load(file: PathBuf) -> Self {
        let values = match std::fs::read(&file) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(Value::Object(map)) => map,
                _ => {
                    // Never overwrite settings we couldn't read.
                    let aside = file.with_extension("unreadable.json");
                    let _ = std::fs::rename(&file, &aside);
                    crate::log!("[Settings] Could not read the settings; kept a copy at {}", aside.display());
                    Map::new()
                }
            },
            Err(_) => Map::new(),
        };
        Self { file, values: Mutex::new(values) }
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.values.lock().get(key).cloned()
    }

    pub fn bool(&self, key: &str, default: bool) -> bool {
        self.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
    }

    pub fn string(&self, key: &str) -> Option<String> {
        self.get(key).and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty())
    }

    pub fn set(&self, key: &str, value: impl Into<Value>) {
        self.change(|map| {
            map.insert(key.into(), value.into());
        });
    }

    pub fn remove(&self, key: &str) {
        self.change(|map| {
            map.remove(key);
        });
    }

    fn change(&self, edit: impl FnOnce(&mut Map<String, Value>)) {
        let mut values = self.values.lock();
        edit(&mut values);
        let bytes = serde_json::to_vec_pretty(&*values).unwrap_or_default();
        if let Err(error) = crate::paths::write_private(&self.file, &bytes) {
            crate::log!("[Settings] Could not save: {error}");
        }
    }
}
