//! Desktop notifications, through the standard org.freedesktop.Notifications service.

use futures_util::StreamExt;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use zbus::zvariant::{Structure, Value};

use crate::service::App;

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// What a notification is about, for when it's clicked.
#[derive(Clone)]
pub enum Context {
    Plain,
    Phone { device: String, id: String, code: Option<String> },
    Pair { device: String, fingerprint: String },
    File(PathBuf),
    Call { device: String },
}

pub struct Toast {
    /// Posting with the same key replaces the earlier notification.
    pub key: String,
    pub title: String,
    pub body: String,
    pub image: Option<Vec<u8>>,
    pub actions: Vec<(String, String)>,
    pub urgent: bool,
    pub context: Context,
}

impl Toast {
    pub fn new(key: impl Into<String>, title: impl Into<String>, body: impl Into<String>, context: Context) -> Self {
        Self { key: key.into(), title: title.into(), body: body.into(), image: None, actions: Vec::new(), urgent: false, context }
    }
}

enum Request {
    Post(Box<Toast>),
    Dismiss(String),
    /// Everything whose key starts with this.
    DismissAll(String),
}

#[derive(Default)]
pub struct Notifier {
    requests: OnceLock<UnboundedSender<Request>>,
}

impl Notifier {
    fn request(&self, request: Request) {
        if let Some(requests) = self.requests.get() {
            let _ = requests.send(request);
        }
    }

    pub fn available(&self) -> bool {
        self.requests.get().is_some()
    }

    pub fn post(&self, toast: Toast) {
        self.request(Request::Post(Box::new(toast)));
    }

    pub fn dismiss(&self, key: &str) {
        self.request(Request::Dismiss(key.into()));
    }

    pub fn dismiss_device(&self, device: &str) {
        self.request(Request::DismissAll(format!("notice-{device}-")));
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Decoded pixels, in the shape the notification service expects.
fn picture(bytes: &[u8]) -> Option<Value<'static>> {
    let image = image::load_from_memory(bytes).ok()?.thumbnail(128, 128).to_rgba8();
    let (width, height) = (image.width() as i32, image.height() as i32);
    Some(Structure::from((width, height, width * 4, true, 8i32, 4i32, image.into_raw())).into())
}

impl App {
    pub async fn start_notifier(self: &Arc<Self>) {
        let Some(bus) = crate::bus::session().await else { return };
        let Ok(proxy) = zbus::Proxy::new(bus, SERVICE, PATH, SERVICE).await else { return };
        let capabilities: Vec<String> = match proxy.call("GetCapabilities", &()).await {
            Ok(list) => list,
            Err(error) => return crate::log!("[Notifications] This desktop shows no notifications: {error}"),
        };
        let inline_reply = capabilities.iter().any(|c| c == "inline-reply");
        let markup = capabilities.iter().any(|c| c == "body-markup");
        let Ok(mut signals) = proxy.receive_all_signals().await else { return };
        let (sender, mut requests) = unbounded_channel();
        let _ = self.notifier.requests.set(sender);
        let app = self.clone();
        tokio::spawn(async move {
            // Ours that are showing, by the service's number.
            let mut shown: HashMap<u32, (String, Context)> = HashMap::new();
            // Focus permission GNOME hands over with a click.
            let mut focus: Option<String> = None;
            loop {
                tokio::select! {
                    Some(request) = requests.recv() => match request {
                        Request::Post(toast) => {
                            let toast = *toast;
                            let replaces = shown.iter().find(|(_, s)| s.0 == toast.key).map_or(0, |(id, _)| *id);
                            let mut actions = vec!["default".to_string(), "Open".to_string()];
                            for (key, label) in toast.actions {
                                actions.push(if key == "reply" && inline_reply { "inline-reply".into() } else { key });
                                actions.push(label);
                            }
                            let mut hints: HashMap<&str, Value> = HashMap::from([("desktop-entry", Value::from("nearo"))]);
                            if toast.urgent {
                                hints.insert("urgency", Value::from(2u8));
                            }
                            if let Some(image) = toast.image.as_deref().and_then(picture) {
                                hints.insert("image-data", image);
                            }
                            let body = if markup { escape(&toast.body) } else { toast.body };
                            let arguments = ("Nearo", replaces, "nearo", toast.title.as_str(), body.as_str(), actions, hints, -1i32);
                            match proxy.call::<_, _, u32>("Notify", &arguments).await {
                                Ok(id) => {
                                    shown.remove(&replaces);
                                    shown.insert(id, (toast.key, toast.context));
                                }
                                Err(error) => crate::log!("[Notifications] Could not show one: {error}"),
                            }
                        }
                        Request::Dismiss(key) => close(&proxy, &mut shown, |k| k == key).await,
                        Request::DismissAll(prefix) => close(&proxy, &mut shown, |k| k.starts_with(&prefix)).await,
                    },
                    Some(signal) = signals.next() => {
                        let header = signal.header();
                        let body = signal.body();
                        match header.member().map(|m| m.as_str()) {
                            Some("ActivationToken") => {
                                focus = body.deserialize::<(u32, String)>().ok().filter(|(id, _)| shown.contains_key(id)).map(|(_, token)| token);
                            }
                            Some("ActionInvoked") => {
                                let Ok((id, action)) = body.deserialize::<(u32, String)>() else { continue };
                                if let Some((_, context)) = shown.get(&id) {
                                    app.toast_clicked(context.clone(), &action, focus.take());
                                }
                            }
                            Some("NotificationReplied") => {
                                let Ok((id, text)) = body.deserialize::<(u32, String)>() else { continue };
                                if let Some((_, Context::Phone { device, id, .. })) = shown.get(&id) {
                                    app.reply(device, id, &text);
                                }
                            }
                            Some("NotificationClosed") => {
                                if let Ok((id, _)) = body.deserialize::<(u32, u32)>() {
                                    shown.remove(&id);
                                }
                            }
                            _ => {}
                        }
                    }
                    else => return,
                }
            }
        });
    }

    fn toast_clicked(self: &Arc<Self>, context: Context, action: &str, focus: Option<String>) {
        let open = |page: &str, device: &str, reply: Option<&str>| {
            if let Some(ui) = self.ui.get() {
                ui.open(Some((page, device, reply)), focus.clone());
            }
        };
        match (context, action) {
            (Context::Phone { device, id, .. }, "dismiss") => self.dismiss_notice(&device, &id),
            (Context::Phone { code: Some(code), .. }, "copy") => self.clipboard.set(&code),
            // GNOME has no text field in notifications, so the window asks instead.
            (Context::Phone { device, id, .. }, "reply") => open("Notifications", &device, Some(&id)),
            (Context::Phone { device, .. }, "default") => open("Notifications", &device, None),
            (Context::Pair { device, fingerprint }, "accept" | "reject") => {
                self.answer_pair(&device, &fingerprint, action == "accept");
            }
            (Context::Pair { device, .. }, _) => open("Overview", &device, None),
            (Context::File(path), "reveal") => crate::plugins::reveal(&path),
            (Context::File(path), _) => crate::plugins::open_path(&path),
            (Context::Call { device }, "mute") => self.mute_ringer(&device),
            (Context::Call { device }, _) => open("Calls", &device, None),
            _ => {}
        }
    }
}

async fn close(proxy: &zbus::Proxy<'_>, shown: &mut HashMap<u32, (String, Context)>, matching: impl Fn(&str) -> bool) {
    let ids: Vec<u32> = shown.iter().filter(|(_, s)| matching(&s.0)).map(|(id, _)| *id).collect();
    for id in ids {
        shown.remove(&id);
        let _: Result<(), _> = proxy.call("CloseNotification", &(id,)).await;
    }
}
