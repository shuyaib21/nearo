//! Commands the user has set up for the phone to run on this computer.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use crate::link::Link;
use crate::packet::Packet;
use crate::prefs::Prefs;
use crate::service::App;

#[derive(Clone, Serialize, Deserialize)]
pub struct Command {
    pub id: String,
    pub name: String,
    pub command: String,
}

pub struct Commands {
    list: Mutex<Vec<Command>>,
    running: Mutex<HashMap<u32, i32>>,
    counter: AtomicU32,
}

const SLEEP_DISPLAY: &str = "busctl --user set-property org.gnome.Mutter.DisplayConfig /org/gnome/Mutter/DisplayConfig org.gnome.Mutter.DisplayConfig PowerSaveMode i 1 2>/dev/null || xset dpms force off";

fn defaults() -> Vec<Command> {
    let command = |id: &str, name: &str, command: &str| Command { id: id.into(), name: name.into(), command: command.into() };
    vec![
        command("cmd_say_hello", "Say Hello", "notify-send Nearo 'Hello from Nearo!'"),
        command("cmd_sleep_display", "Sleep Display", SLEEP_DISPLAY),
        command("cmd_mute_audio", "Toggle Mute", "pactl set-sink-mute @DEFAULT_SINK@ toggle"),
        command("cmd_lock", "Lock Screen", "loginctl lock-session"),
    ]
}

impl Commands {
    pub fn load(prefs: &Prefs) -> Self {
        let saved = prefs.get("commands").and_then(|v| serde_json::from_value(v).ok());
        Self { list: Mutex::new(saved.unwrap_or_else(defaults)), running: Mutex::default(), counter: AtomicU32::new(0) }
    }

    pub fn all(&self) -> Vec<Command> {
        self.list.lock().clone()
    }

    pub fn list(&self) -> Packet {
        let list: serde_json::Map<String, Value> =
            self.list.lock().iter().map(|c| (c.id.clone(), json!({ "name": c.name, "command": c.command }))).collect();
        // The list travels as a JSON string inside the packet.
        Packet::new("kdeconnect.runcommand", json!({ "commandList": Value::Object(list).to_string(), "canAddCommand": true }))
    }
}

impl App {
    /// Changes the list and tells every connected device.
    pub fn edit_commands(&self, edit: impl FnOnce(&mut Vec<Command>)) {
        let list = {
            let mut list = self.commands.list.lock();
            edit(&mut list);
            json!(*list)
        };
        self.prefs.set("commands", list);
        for link in self.state.lock().connected() {
            link.send(self.commands.list());
        }
        self.touch();
    }

    pub fn on_command(self: &Arc<Self>, link: &Arc<Link>, packet: &Packet) {
        if packet.is("requestCommandList") {
            link.send(self.commands.list());
        } else if let Some(key) = packet.str("key") {
            self.run_command(key, Some(link.clone()));
        } else if packet.is("stop") {
            for group in self.commands.running.lock().values() {
                // Each command leads its own process group, so its children stop too.
                unsafe { libc::killpg(*group, libc::SIGTERM) };
            }
        }
    }

    pub fn run_command(self: &Arc<Self>, key: &str, link: Option<Arc<Link>>) {
        let Some(command) = self.commands.list.lock().iter().find(|c| c.id == key).cloned() else { return };
        let id = self.commands.counter.fetch_add(1, Ordering::Relaxed) + 1;
        crate::log!("[Commands] Running “{}”", command.name);
        let report = move |body: Value| {
            if let Some(link) = &link {
                let mut body = body;
                body["id"] = json!(id);
                link.send(Packet::new("kdeconnect.runcommand.output", body));
            }
        };
        report(json!({ "commandStarted": true, "command": command.command }));
        let child = tokio::process::Command::new("/bin/sh")
            .args(["-c", &command.command])
            .current_dir(crate::paths::home())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                crate::log!("[Commands] “{}” did not start: {error}", command.name);
                return report(json!({ "commandFinished": true, "success": false, "exitCode": -1 }));
            }
        };
        if let Some(pid) = child.id() {
            self.commands.running.lock().insert(id, pid as i32);
        }
        let app = self.clone();
        tokio::spawn(async move {
            let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
            let report = &report;
            let output = async {
                tokio::join!(
                    lines(stdout, |line| report(json!({ "commandOutput": true, "stdout": [line], "stderr": [] }))),
                    lines(stderr, |line| report(json!({ "commandOutput": true, "stdout": [], "stderr": [line] }))),
                )
            };
            // A command may leave a background program holding its output open,
            // so the shell's exit is what counts.
            tokio::pin!(output);
            let status = tokio::select! {
                status = child.wait() => {
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(300), &mut output).await;
                    status
                }
                _ = &mut output => child.wait().await,
            };
            app.commands.running.lock().remove(&id);
            let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
            report(json!({ "commandFinished": true, "success": code == 0, "exitCode": code }));
        });
    }
}

async fn lines(stream: Option<impl AsyncRead + Unpin>, mut each: impl FnMut(String)) {
    let Some(stream) = stream else { return };
    let mut reader = BufReader::new(stream).split(b'\n');
    while let Ok(Some(line)) = reader.next_segment().await {
        let line = String::from_utf8_lossy(&line).trim_end().to_string();
        if !line.is_empty() {
            each(line);
        }
    }
}
