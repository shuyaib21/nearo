//! The phone as this computer's trackpad and keyboard.
//!
//! On X11 events go through XTEST. On Wayland they go through the desktop's
//! remote-desktop portal, which asks the user for permission once.

use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use crate::link::Link;
use crate::packet::Packet;
use crate::service::App;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Event {
    Move(f64, f64),
    Button(Button, bool),
    /// Positive is right and down.
    Scroll(f64, f64),
    /// A keysym with the modifiers held.
    Key(u32, Vec<u32>),
    Text(String),
}

const CONTROL: u32 = 0xffe3;
const ALT: u32 = 0xffe9;
const SHIFT: u32 = 0xffe1;
const SUPER: u32 = 0xffeb;

/// KDE Connect's special keys, in its order, as X keysyms.
const SPECIAL: [u32; 33] = [
    0, 0xff08, 0xff09, 0xff0d, 0xff51, 0xff52, 0xff53, 0xff54, 0xff55, 0xff56, 0xff50, 0xff57, 0xff0d, 0xffff, 0xff1b, 0, 0,
    CONTROL, ALT, SHIFT, SUPER, 0xffbe, 0xffbf, 0xffc0, 0xffc1, 0xffc2, 0xffc3, 0xffc4, 0xffc5, 0xffc6, 0xffc7, 0xffc8, 0xffc9,
];

fn keysym(character: char) -> u32 {
    match character {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        ' '..='~' | '\u{a0}'..='\u{ff}' => character as u32,
        other => 0x0100_0000 | other as u32,
    }
}

/// Turns a packet into input events.
pub fn events(packet: &Packet) -> Vec<Event> {
    use Button::*;
    let click = |button| vec![Event::Button(button, true), Event::Button(button, false)];
    let (dx, dy) = (packet.number("dx"), packet.number("dy"));
    if packet.is("singleclick") {
        return click(Left);
    }
    if packet.is("doubleclick") {
        return [click(Left), click(Left)].concat();
    }
    if packet.is("middleclick") {
        return click(Middle);
    }
    if packet.is("rightclick") {
        return click(Right);
    }
    if packet.is("singlehold") {
        return vec![Event::Button(Left, true)];
    }
    if packet.is("singlerelease") {
        return vec![Event::Button(Left, false)];
    }
    if packet.is("scroll") {
        return vec![Event::Scroll(dx, -dy)];
    }
    let held: Vec<u32> = [("ctrl", CONTROL), ("alt", ALT), ("shift", SHIFT), ("super", SUPER)]
        .into_iter()
        .filter(|(name, _)| packet.is(name))
        .map(|(_, key)| key)
        .collect();
    let special = usize::try_from(packet.int("specialKey", 0)).ok().and_then(|i| SPECIAL.get(i)).copied().filter(|k| *k != 0);
    if let Some(key) = special {
        return vec![Event::Key(key, held)];
    }
    if let Some(text) = packet.text("key") {
        let mut characters = text.chars();
        // Shift is already part of the character, so it only counts for shortcuts.
        let shortcut = held.iter().any(|k| *k != SHIFT);
        return match (characters.next(), characters.next()) {
            (Some(one), None) if shortcut => vec![Event::Key(keysym(one.to_ascii_lowercase()), held)],
            _ => vec![Event::Text(text.chars().take(4096).collect())],
        };
    }
    if dx != 0.0 || dy != 0.0 {
        return vec![Event::Move(dx, dy)];
    }
    Vec::new()
}

#[derive(Default)]
pub struct Input {
    x11: OnceLock<Option<std::sync::mpsc::Sender<Event>>>,
    portal: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Event>>>,
    /// See PortalState.
    portal_state: AtomicU8,
}

/// Whether the desktop lets Nearo move the pointer.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Access {
    Allowed,
    /// The portal will ask.
    Ask,
    Asking,
    Unavailable,
}

const IDLE: u8 = 0;
const ASKING: u8 = 1;
const ACTIVE: u8 = 2;
const REFUSED: u8 = 3;

pub fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

impl Input {
    pub fn access(&self) -> Access {
        if is_wayland() {
            return match self.portal_state.load(Ordering::Relaxed) {
                ACTIVE => Access::Allowed,
                ASKING => Access::Asking,
                _ => Access::Ask,
            };
        }
        match self.x11() {
            Some(_) => Access::Allowed,
            None => Access::Unavailable,
        }
    }

    fn x11(&self) -> Option<&std::sync::mpsc::Sender<Event>> {
        self.x11.get_or_init(x11::start).as_ref()
    }
}

impl App {
    pub fn on_input(self: &Arc<Self>, link: &Arc<Link>, packet: &Packet) {
        for event in events(packet) {
            self.synthesize(event);
        }
        if packet.is("sendAck") {
            let mut echo = packet.body.clone();
            echo.remove("sendAck");
            echo.insert("isAck".into(), json!(true));
            link.send(Packet::new("kdeconnect.mousepad.echo", echo.into()));
        }
    }

    fn synthesize(self: &Arc<Self>, event: Event) {
        if !is_wayland() {
            if let Some(x11) = self.input.x11() {
                let _ = x11.send(event);
            }
            return;
        }
        let sent = self.input.portal.lock().as_ref().is_some_and(|p| p.send(event).is_ok());
        // Ask when the phone first tries, but don't nag after a refusal.
        if !sent && self.input.portal_state.load(Ordering::Relaxed) == IDLE {
            self.request_input_access();
        }
    }

    /// Asks the desktop for permission to move the pointer and type.
    pub fn request_input_access(self: &Arc<Self>) {
        if !is_wayland() || matches!(self.input.portal_state.swap(ASKING, Ordering::Relaxed), ASKING | ACTIVE) {
            if self.input.portal.lock().is_some() {
                self.input.portal_state.store(ACTIVE, Ordering::Relaxed);
            }
            return;
        }
        self.touch();
        let app = self.clone();
        tokio::spawn(async move {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let started = || {
                *app.input.portal.lock() = Some(sender);
                app.input.portal_state.store(ACTIVE, Ordering::Relaxed);
                app.touch();
            };
            let result = portal::run(&app, receiver, started).await;
            *app.input.portal.lock() = None;
            app.input.portal_state.store(if result.is_err() { REFUSED } else { IDLE }, Ordering::Relaxed);
            if let Err(error) = result {
                crate::log!("[Input] The desktop didn’t allow remote input: {error}");
            }
            app.touch();
        });
    }
}

mod x11 {
    use super::{Button, Event};
    use std::collections::HashMap;
    use std::sync::mpsc::{channel, Sender};
    use std::time::Duration;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT};
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

    pub fn start() -> Option<Sender<Event>> {
        let mut keyboard = match Keyboard::connect() {
            Ok(keyboard) => keyboard,
            Err(error) => {
                crate::log!("[Input] No X11 input: {error}");
                return None;
            }
        };
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            while let Ok(event) = receiver.recv() {
                if let Err(error) = keyboard.handle(event) {
                    crate::log!("[Input] {error}");
                }
            }
        });
        Some(sender)
    }

    struct Keyboard {
        connection: RustConnection,
        root: u32,
        /// Pixels scrolled that don't make up a wheel click yet.
        scroll: (f64, f64),
        /// Fractions of a pixel left over from the last move.
        rest: (f64, f64),
        /// A key without a symbol, borrowed for characters the layout lacks.
        spare: Option<u8>,
    }

    impl Keyboard {
        fn connect() -> AnyResult<Self> {
            let (connection, screen) = x11rb::connect(None)?;
            connection.xtest_get_version(2, 2)?.reply()?;
            let root = connection.setup().roots[screen].root;
            Ok(Self { connection, root, scroll: (0.0, 0.0), rest: (0.0, 0.0), spare: None })
        }

        fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> AnyResult<()> {
            self.connection.xtest_fake_input(kind, detail, 0, self.root, x, y, 0)?;
            Ok(())
        }

        fn handle(&mut self, event: Event) -> AnyResult<()> {
            match event {
                Event::Move(dx, dy) => {
                    let (x, y) = (self.rest.0 + dx, self.rest.1 + dy);
                    self.rest = (x.fract(), y.fract());
                    // Detail 1 makes the motion relative.
                    self.fake(MOTION_NOTIFY_EVENT, 1, x.trunc() as i16, y.trunc() as i16)?;
                }
                Event::Button(button, down) => {
                    let detail = match button {
                        Button::Left => 1,
                        Button::Middle => 2,
                        Button::Right => 3,
                    };
                    self.fake(if down { BUTTON_PRESS_EVENT } else { BUTTON_RELEASE_EVENT }, detail, 0, 0)?;
                }
                Event::Scroll(dx, dy) => {
                    self.scroll.0 += dx;
                    self.scroll.1 += dy;
                    // Buttons 4 to 7 are the wheel: up, down, left, right.
                    for (amount, less, more) in [(&mut self.scroll.1, 4, 5), (&mut self.scroll.0, 6, 7)] {
                        let clicks = (*amount / 15.0).trunc().clamp(-10.0, 10.0);
                        *amount = if clicks.abs() == 10.0 { 0.0 } else { *amount - clicks * 15.0 };
                        for _ in 0..clicks.abs() as u32 {
                            let button = if clicks < 0.0 { less } else { more };
                            self.connection.xtest_fake_input(BUTTON_PRESS_EVENT, button, 0, self.root, 0, 0, 0)?;
                            self.connection.xtest_fake_input(BUTTON_RELEASE_EVENT, button, 0, self.root, 0, 0, 0)?;
                        }
                    }
                }
                Event::Key(symbol, held) => {
                    let keys = self.layout()?;
                    let modifiers: Vec<u8> = held.iter().filter_map(|m| keys.get(m).map(|k| k.0)).collect();
                    self.press(&keys, symbol, &modifiers)?;
                }
                Event::Text(text) => {
                    let mut keys = self.layout()?;
                    for character in text.chars() {
                        let symbol = super::keysym(character);
                        if !keys.contains_key(&symbol) {
                            self.borrow_key(&keys, symbol)?;
                            keys = self.layout()?;
                        }
                        self.press(&keys, symbol, &[])?;
                    }
                }
            }
            self.connection.flush()?;
            Ok(())
        }

        /// Symbols on the current layout: the key, and whether it needs Shift.
        fn layout(&self) -> AnyResult<HashMap<u32, (u8, bool)>> {
            let setup = self.connection.setup();
            let first = setup.min_keycode;
            let reply = self.connection.get_keyboard_mapping(first, setup.max_keycode - first + 1)?.reply()?;
            let width = reply.keysyms_per_keycode as usize;
            let mut keys = HashMap::new();
            for (index, symbols) in reply.keysyms.chunks(width.max(1)).enumerate() {
                for (level, symbol) in symbols.iter().take(2).enumerate().filter(|(_, s)| **s != 0) {
                    let entry = (first + index as u8, level == 1);
                    keys.entry(*symbol).and_modify(|old: &mut (u8, bool)| if old.1 && !entry.1 { *old = entry }).or_insert(entry);
                }
            }
            Ok(keys)
        }

        fn borrow_key(&mut self, keys: &HashMap<u32, (u8, bool)>, symbol: u32) -> AnyResult<()> {
            let setup = self.connection.setup();
            let spare = match self.spare {
                Some(key) => key,
                None => {
                    let reply = self.connection.get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)?.reply()?;
                    let width = reply.keysyms_per_keycode as usize;
                    let used: Vec<u8> = keys.values().map(|k| k.0).collect();
                    let free = reply.keysyms.chunks(width.max(1)).enumerate().rev().find(|(index, symbols)| {
                        symbols.iter().all(|s| *s == 0) && !used.contains(&(setup.min_keycode + *index as u8))
                    });
                    let key = setup.min_keycode + free.ok_or("no spare key to type this character with")?.0 as u8;
                    self.spare = Some(key);
                    key
                }
            };
            self.connection.change_keyboard_mapping(1, spare, 2, &[symbol, symbol])?.check()?;
            // Programs need a moment to learn the new mapping.
            std::thread::sleep(Duration::from_millis(30));
            Ok(())
        }

        fn press(&self, keys: &HashMap<u32, (u8, bool)>, symbol: u32, modifiers: &[u8]) -> AnyResult<()> {
            let Some(&(key, shifted)) = keys.get(&symbol) else { return Ok(()) };
            let shift = keys.get(&super::SHIFT).map(|k| k.0).filter(|k| shifted && !modifiers.contains(k));
            let held: Vec<u8> = modifiers.iter().copied().chain(shift).collect();
            for key in &held {
                self.fake(KEY_PRESS_EVENT, *key, 0, 0)?;
            }
            self.fake(KEY_PRESS_EVENT, key, 0, 0)?;
            self.fake(KEY_RELEASE_EVENT, key, 0, 0)?;
            for key in held.iter().rev() {
                self.fake(KEY_RELEASE_EVENT, *key, 0, 0)?;
            }
            self.connection.flush()?;
            if Some(key) == self.spare {
                // Let the character arrive before the key means something else.
                std::thread::sleep(Duration::from_millis(30));
            }
            Ok(())
        }
    }
}

mod portal {
    use super::{keysym, Button, Event, HashMap};
    use crate::identity::AnyResult;
    use crate::service::App;
    use futures_util::StreamExt;
    use std::time::Duration;
    use tokio::sync::mpsc::UnboundedReceiver;
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    const SERVICE: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";
    type Options<'a> = HashMap<&'a str, Value<'a>>;

    /// Makes a portal request and waits for the user's answer.
    async fn request<B>(bus: &zbus::Connection, proxy: &zbus::Proxy<'_>, method: &str, body: impl FnOnce(String) -> B) -> AnyResult<HashMap<String, OwnedValue>>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let token = format!("nearo_{}", crate::util::token(6));
        let sender = bus.unique_name().ok_or("no bus name")?.trim_start_matches(':').replace('.', "_");
        let path = format!("{PATH}/request/{sender}/{token}");
        let answer = zbus::Proxy::new(bus, SERVICE, path, "org.freedesktop.portal.Request").await?;
        // Listen first: the answer may come before the call returns.
        let mut responses = answer.receive_signal("Response").await?;
        let _: OwnedObjectPath = proxy.call(method, &body(token)).await?;
        let response = tokio::time::timeout(Duration::from_secs(180), responses.next()).await?.ok_or("the portal went away")?;
        let (code, results): (u32, HashMap<String, OwnedValue>) = response.body().deserialize()?;
        if code == 0 { Ok(results) } else { Err("the request was declined".into()) }
    }

    /// Ends the session, and GNOME's "sharing" sign with it, when the phone is idle.
    const IDLE_LIMIT: Duration = Duration::from_secs(300);

    pub async fn run(app: &App, mut events: UnboundedReceiver<Event>, started: impl FnOnce()) -> AnyResult<()> {
        let bus = crate::bus::session().await.ok_or("no session bus")?;
        let proxy = zbus::Proxy::new(bus, SERVICE, PATH, "org.freedesktop.portal.RemoteDesktop").await?;
        let session_token = format!("nearo_{}", crate::util::token(6));
        let created = request(bus, &proxy, "CreateSession", |token| {
            (Options::from([("handle_token", token.into()), ("session_handle_token", session_token.clone().into())]),)
        })
        .await?;
        let handle: String = created.get("session_handle").ok_or("the portal opened no session")?.try_clone()?.try_into()?;
        let session = OwnedObjectPath::try_from(handle)?;
        let restore = app.prefs.string("remoteInputToken");
        request(bus, &proxy, "SelectDevices", |token| {
            // 1 is the keyboard, 2 the pointer. Mode 2 remembers the permission.
            let mut options = Options::from([("handle_token", token.into()), ("types", Value::from(3u32)), ("persist_mode", Value::from(2u32))]);
            if let Some(token) = restore {
                options.insert("restore_token", token.into());
            }
            (session.clone(), options)
        })
        .await?;
        let results = request(bus, &proxy, "Start", |token| (session.clone(), "", Options::from([("handle_token", token.into())]))).await?;
        if let Some(token) = results.get("restore_token").and_then(|v| v.try_clone().ok()).and_then(|v| String::try_from(v).ok()) {
            app.prefs.set("remoteInputToken", token);
        }
        let control = zbus::Proxy::new(bus, SERVICE, session.clone(), "org.freedesktop.portal.Session").await?;
        let mut closed = control.receive_signal("Closed").await?;
        started();
        let desktop = Desktop { proxy, session };
        let mut next = None;
        loop {
            let event = match next.take() {
                Some(event) => event,
                None => tokio::select! {
                    event = tokio::time::timeout(IDLE_LIMIT, events.recv()) => match event {
                        Ok(Some(event)) => event,
                        _ => {
                            let _: Result<(), _> = control.call("Close", &()).await;
                            return Ok(());
                        }
                    },
                    // Stopped from the top bar: that's a no until it's allowed again in Settings.
                    _ = closed.next() => return Err("it was stopped from the desktop".into()),
                },
            };
            let event = match event {
                Event::Move(mut dx, mut dy) => {
                    // Join moves that have piled up, so the pointer doesn't lag.
                    while let Ok(event) = events.try_recv() {
                        match event {
                            Event::Move(x, y) => (dx, dy) = (dx + x, dy + y),
                            other => {
                                next = Some(other);
                                break;
                            }
                        }
                    }
                    Event::Move(dx, dy)
                }
                other => other,
            };
            desktop.send(app, event).await?;
        }
    }

    struct Desktop<'a> {
        proxy: zbus::Proxy<'a>,
        session: OwnedObjectPath,
    }

    impl Desktop<'_> {
        /// Waits for each answer: the portal may otherwise handle a key's
        /// release before its press, and the key would repeat forever.
        async fn send(&self, app: &App, event: Event) -> zbus::Result<()> {
            let options = Options::new;
            let session = &self.session;
            match event {
                Event::Move(dx, dy) => self.proxy.call("NotifyPointerMotion", &(session, options(), dx, dy)).await,
                Event::Scroll(dx, dy) => self.proxy.call("NotifyPointerAxis", &(session, options(), dx, dy)).await,
                Event::Button(button, down) => {
                    // Linux input event codes.
                    let code = match button {
                        Button::Left => 0x110,
                        Button::Right => 0x111,
                        Button::Middle => 0x112,
                    };
                    self.proxy.call("NotifyPointerButton", &(session, options(), code, u32::from(down))).await
                }
                Event::Key(symbol, held) => self.press(symbol, &held).await,
                Event::Text(text) => {
                    // Desktops drop characters the keyboard layout doesn't have,
                    // such as Bangla on an English one. Those are pasted.
                    let mut rest = text.as_str();
                    while let Some(first) = rest.chars().next() {
                        let plain = first.is_ascii();
                        let end = rest.find(|c: char| c.is_ascii() != plain).unwrap_or(rest.len());
                        let (part, after) = rest.split_at(end);
                        rest = after;
                        if plain {
                            for symbol in part.chars().map(keysym) {
                                self.press(symbol, &[]).await?;
                            }
                        } else {
                            self.paste(app, part).await?;
                        }
                    }
                    Ok(())
                }
            }
        }

        async fn key(&self, symbol: u32, down: bool) -> zbus::Result<()> {
            self.proxy.call("NotifyKeyboardKeysym", &(&self.session, Options::new(), symbol as i32, u32::from(down))).await
        }

        async fn press(&self, symbol: u32, held: &[u32]) -> zbus::Result<()> {
            for modifier in held {
                self.key(*modifier, true).await?;
            }
            self.key(symbol, true).await?;
            self.key(symbol, false).await?;
            for modifier in held.iter().rev() {
                self.key(*modifier, false).await?;
            }
            Ok(())
        }

        /// Pastes, then puts back what was on the clipboard.
        async fn paste(&self, app: &App, text: &str) -> zbus::Result<()> {
            let before = app.clipboard.get().await;
            app.clipboard.lend(text);
            tokio::time::sleep(Duration::from_millis(120)).await;
            self.press('v' as u32, &[super::CONTROL]).await?;
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Some(before) = before {
                app.clipboard.lend(&before);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(body: serde_json::Value) -> Vec<Event> {
        events(&Packet::new("kdeconnect.mousepad.request", body))
    }

    #[test]
    fn packets_become_events() {
        assert_eq!(read(json!({ "dx": 3.5, "dy": -2 })), [Event::Move(3.5, -2.0)]);
        assert_eq!(read(json!({ "scroll": true, "dx": 0, "dy": 20 })), [Event::Scroll(0.0, -20.0)]);
        assert_eq!(read(json!({ "specialKey": 12 })), [Event::Key(0xff0d, vec![])]);
        assert_eq!(read(json!({ "key": "C", "ctrl": true, "shift": true })), [Event::Key('c' as u32, vec![CONTROL, SHIFT])]);
        assert_eq!(read(json!({ "key": "আমি" })), [Event::Text("আমি".into())]);
        assert_eq!(read(json!({ "specialKey": 99 })), []);
        assert_eq!(read(json!({})), []);
    }

    #[test]
    fn keysyms() {
        assert_eq!(keysym('a'), 0x61);
        assert_eq!(keysym('é'), 0xe9);
        assert_eq!(keysym('আ'), 0x0100_0986);
    }
}
