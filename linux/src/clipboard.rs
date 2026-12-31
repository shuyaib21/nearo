//! Shares copied text with the phone, both ways.
//!
//! GNOME only lets the focused Wayland window read the clipboard, but keeps
//! the X11 clipboard in step with it, so there Nearo reads that one. Other
//! Wayland desktops offer a protocol for clipboard tools, which arboard uses.

use parking_lot::Mutex;
use serde_json::json;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::link::Link;
use crate::packet::Packet;
use crate::service::App;

enum Request {
    Set(String),
    Get(tokio::sync::oneshot::Sender<Option<String>>),
    /// Something may have been copied.
    Check,
}

#[derive(Default)]
pub struct Clipboard {
    requests: OnceLock<Sender<Request>>,
    /// The latest text seen in either direction, so it isn't echoed back.
    latest: Mutex<(String, i64)>,
}

impl Clipboard {
    pub fn set(&self, text: &str) {
        *self.latest.lock() = (text.into(), crate::util::now_ms());
        if let Some(requests) = self.requests.get() {
            let _ = requests.send(Request::Set(text.into()));
        }
    }

    /// Puts text on the clipboard for a moment, without sharing it.
    pub fn lend(&self, text: &str) {
        self.latest.lock().0 = text.into();
        if let Some(requests) = self.requests.get() {
            let _ = requests.send(Request::Set(text.into()));
        }
    }

    pub async fn get(&self) -> Option<String> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.requests.get()?.send(Request::Get(sender)).ok()?;
        tokio::time::timeout(Duration::from_secs(2), receiver).await.ok()?.ok()?
    }
}

impl App {
    pub fn start_clipboard(self: &Arc<Self>) {
        let (sender, receiver) = channel();
        let _ = self.clipboard.requests.set(sender.clone());
        let app = self.clone();
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        std::thread::spawn(move || {
            // The clipboard object must stay alive: on X11 it answers other
            // programs that paste what was set here.
            let mut attempts = 0;
            let mut clipboard = loop {
                match arboard::Clipboard::new() {
                    Ok(clipboard) => break clipboard,
                    // At login Nearo can start before the desktop is ready.
                    Err(_) if attempts < 24 => std::thread::sleep(Duration::from_secs(5)),
                    Err(error) => return crate::log!("[Clipboard] Not available: {error}"),
                }
                attempts += 1;
            };
            let poll = !watch(sender) || (wayland && !desktop.contains("GNOME"));
            if let Ok(text) = clipboard.get_text() {
                app.clipboard.latest.lock().0 = text;
            }
            loop {
                let request = if poll {
                    match receiver.recv_timeout(Duration::from_secs(1)) {
                        Err(RecvTimeoutError::Timeout) => Ok(Request::Check),
                        other => other.map_err(|_| ()),
                    }
                } else {
                    receiver.recv().map_err(|_| ())
                };
                match request {
                    Ok(Request::Set(text)) => {
                        if let Err(error) = clipboard.set_text(text) {
                            crate::log!("[Clipboard] Could not copy: {error}");
                        }
                    }
                    Ok(Request::Get(reply)) => {
                        let _ = reply.send(clipboard.get_text().ok().filter(|t| !t.is_empty()));
                    }
                    Ok(Request::Check) => {
                        if let Ok(text) = clipboard.get_text() {
                            app.copied(text);
                        }
                    }
                    Err(()) => return,
                }
            }
        });
    }

    /// Text was copied on this computer.
    fn copied(&self, text: String) {
        {
            let mut latest = self.clipboard.latest.lock();
            if text.is_empty() || latest.0 == text {
                return;
            }
            *latest = (text.clone(), crate::util::now_ms());
        }
        let targets: Vec<Arc<Link>> = {
            let state = self.state.lock();
            state.connected().into_iter().filter(|l| state.wants_clipboard(l.id())).collect()
        };
        for link in targets {
            link.send(Packet::new("kdeconnect.clipboard", json!({ "content": text })));
        }
    }

    pub fn on_clipboard(&self, link: &Arc<Link>, packet: &Packet) {
        if !self.state.lock().wants_clipboard(link.id()) {
            return;
        }
        let Some(text) = packet.text("content") else { return };
        let connecting = packet.kind == "kdeconnect.clipboard.connect";
        {
            let latest = self.clipboard.latest.lock();
            // On connecting, the newer clipboard wins.
            if latest.0 == text || (connecting && packet.int("timestamp", 0) <= latest.1) {
                return;
            }
        }
        self.clipboard.set(text);
    }

    pub fn send_clipboard(&self, device: &str, text: &str) -> bool {
        let allowed = self.state.lock().wants_clipboard(device);
        allowed && !text.is_empty() && self.request(device, "kdeconnect.clipboard", json!({ "content": text }))
    }
}

/// Reports every change of the X11 clipboard's owner. Returns false without X11.
fn watch(sender: Sender<Request>) -> bool {
    use x11rb::connection::Connection;
    use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
    use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};
    use x11rb::protocol::Event;
    let connect = || -> Result<_, Box<dyn std::error::Error>> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        let clipboard = connection.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
        connection.xfixes_query_version(5, 0)?.reply()?;
        let window = connection.generate_id()?;
        connection.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new())?;
        connection.xfixes_select_selection_input(window, clipboard, SelectionEventMask::SET_SELECTION_OWNER)?;
        connection.flush()?;
        Ok(connection)
    };
    let Ok(connection) = connect() else { return false };
    std::thread::spawn(move || {
        while let Ok(event) = connection.wait_for_event() {
            if matches!(event, Event::XfixesSelectionNotify(_)) {
                // Give the new owner a moment to offer the text.
                std::thread::sleep(Duration::from_millis(50));
                if sender.send(Request::Check).is_err() {
                    return;
                }
            }
        }
    });
    true
}
