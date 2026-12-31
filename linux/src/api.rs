//! The JSON interface behind both the app's window and the browser. It
//! answers the same requests as the Mac app's WebWorkspace.swift, so both
//! platforms share one interface in Nearo/Web.

use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::device::{Device, DriveState, Notice, Thread, TransferStatus};
use crate::discovery::Tailscale;
use crate::service::App;

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

pub struct Response {
    pub status: u16,
    pub mime: &'static str,
    pub body: Vec<u8>,
    pub location: Option<String>,
}

impl Response {
    pub fn new(mime: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self { status: 200, mime, body: body.into(), location: None }
    }

    pub fn json(value: &Value) -> Self {
        Self::new("application/json", value.to_string())
    }

    pub fn error(status: u16, message: &str) -> Self {
        Self { status, ..Self::json(&json!({ "error": message })) }
    }
}

/// Only style attributes may be inline: the theme previews need them.
pub const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; style-src-attr 'unsafe-inline'; img-src 'self' blob: data:; connect-src 'self'; frame-ancestors 'none'; form-action 'none'; base-uri 'none'";

#[derive(Deserialize, Default)]
#[serde(default)]
struct Action {
    name: String,
    device: Option<String>,
    id: Option<String>,
    text: Option<String>,
    value: Option<String>,
    sim: Option<String>,
    addresses: Vec<String>,
    paths: Vec<String>,
    input: Option<Value>,
}

const GONE: &str = "This item is no longer available. Refresh and try again.";

/// Pages, scripts and icons, compiled into the program.
pub fn resource(path: &str, desktop: bool) -> Option<Response> {
    macro_rules! built {
        ($name:literal) => {
            include_str!(concat!(env!("OUT_DIR"), "/", $name))
        };
    }
    Some(match path {
        "/" => Response::new("text/html; charset=utf-8", built!("index.html")),
        "/workspace.css" => Response::new("text/css; charset=utf-8", built!("workspace.css")),
        "/workspace.js" => Response::new("text/javascript; charset=utf-8", built!("workspace.js")),
        "/nearo-logo.png" => Response::new("image/png", &include_bytes!("../../Nearo/Assets.xcassets/NearoLogo.imageset/NearoLogo@3x.png")[..]),
        // The small extra windows exist only in the app.
        "/panel.css" if desktop => Response::new("text/css; charset=utf-8", include_str!("../ui/panel.css")),
        "/panel.js" if desktop => Response::new("text/javascript; charset=utf-8", include_str!("../ui/panel.js")),
        "/call" | "/ring" if desktop => Response::new("text/html; charset=utf-8", include_str!("../ui/panel.html")),
        _ => return None,
    })
}

/// `desktop` is the app's own window, which may do a little more than a browser.
pub async fn handle(app: &Arc<App>, request: &Request, desktop: bool) -> Response {
    let result = match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/state") => Ok(Response::json(&state(app, &request.query, desktop))),
        ("GET", "/api/image") => image(app, &request.query).await,
        ("POST", "/api/action") => match serde_json::from_slice::<Action>(&request.body) {
            Ok(action) => perform(app, action, desktop).await.map(|()| Response::json(&json!({}))),
            Err(_) => Err("Invalid request.".into()),
        },
        _ => return Response::error(404, "Page not found."),
    };
    result.unwrap_or_else(|message| Response::error(400, &message))
}

// MARK: State

fn state(app: &Arc<App>, query: &HashMap<String, String>, desktop: bool) -> Value {
    let page = query.get("page").map_or("Overview", String::as_str);
    let theme = app.prefs.string("theme").unwrap_or_else(|| "Nearo".into());
    let mut result = json!({
        "appearance": app.prefs.string("appearance").unwrap_or_else(|| "system".into()),
        "theme": theme, "themeColors": crate::theme::colors(&theme),
        "reduceMotion": app.prefs.bool("reduceMotion", false),
    });
    if page == "Settings" {
        result["settings"] = settings(app, desktop);
        result["themeOptions"] = crate::theme::THEMES.iter().map(|t| t.0).collect();
        result["themePalettes"] = crate::theme::THEMES.iter().map(|t| (t.0.to_string(), crate::theme::colors(t.0))).collect::<serde_json::Map<_, _>>().into();
    }
    let drives = app.drives_enabled();
    let mut state = app.state.lock();
    if let Some(link) = state.pair_request() {
        result["request"] = json!({ "id": link.id(), "name": link.name(), "code": link.code().unwrap_or_default(), "fingerprint": link.fingerprint });
    }
    let devices = summaries(&mut state);
    let find = |id: &str| devices.iter().find(|d| d["id"] == id);
    let wanted = query.get("device").and_then(|id| find(id));
    let shown = wanted.or_else(|| state.selected.as_deref().and_then(find)).or(devices.first()).cloned();
    if let Some(shown) = shown {
        let id = shown["id"].as_str().unwrap_or_default().to_string();
        if desktop && shown["online"] == true && state.selected.as_deref() != Some(&id) {
            // The tray follows the device being looked at.
            state.selected = Some(id.clone());
            app.touch();
        }
        let sims = sim_names(&id, state.device(&id));
        let transfers: Vec<Value> = match page {
            "Files" => state.transfers.iter().filter(|t| t.device == id).map(transfer).collect(),
            _ => Vec::new(),
        };
        let mut detail = detail(state.device(&id), page, query.get("thread").map(String::as_str), shown["online"] == true, shown["status"] == "Nearby", drives);
        if matches!(page, "Contacts" | "Messages") {
            detail["sims"] = sims;
        }
        if page == "Files" {
            detail["transfers"] = json!(transfers);
        }
        if page == "Commands" {
            detail["commands"] = app.commands.all().iter().map(|c| json!({ "id": c.id, "name": c.name, "code": c.command })).collect();
        }
        result["device"] = json!(id);
        result["detail"] = detail;
    }
    let commands = app.commands.all().len();
    result["devices"] = devices
        .into_iter()
        .map(|mut d| {
            d["commands"] = json!(commands);
            d
        })
        .collect();
    result["selected"] = json!(state.selected.clone().unwrap_or_default());
    result
}

/// Connected devices, then nearby ones, then paired ones that are away.
fn summaries(state: &mut crate::service::State) -> Vec<Value> {
    let mut rows: Vec<(u8, String, Value)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for link in state.connected() {
        seen.insert(link.id().to_string());
        let info = link.info().clone();
        let device = state.device(&info.id);
        let line = device.battery.map_or("Connected".into(), |b| format!("Connected · {b}%"));
        let octets: Vec<u8> = link.host.split('.').filter_map(|o| o.parse().ok()).collect();
        // Tailscale addresses are in 100.64.0.0/10.
        let tailscale = octets.len() == 4 && octets[0] == 100 && (64..128).contains(&octets[1]);
        let mut row = summary(&info.id, &info.name, &info.kind, "Connected", &line, device);
        row["connection"] = json!(if tailscale { "Tailscale" } else { "Wi-Fi" });
        row["canLock"] = json!(info.accepts("kdeconnect.lock.request"));
        row["remoteInput"] = json!(info.accepts("kdeconnect.mousepad.request"));
        row["canSyncCalls"] = json!(matches!(info.kind.as_str(), "phone" | "tablet"));
        rows.push((0, info.name.to_lowercase(), row));
    }
    // Connected but not verified: never paired, or its certificate changed. Pairing fixes both.
    let mut nearby: Vec<crate::packet::DeviceInfo> = state.links.values().filter(|l| !l.is_paired() && !l.is_closed()).map(|l| l.info().clone()).collect();
    nearby.extend(state.nearby.values().map(|n| n.0.clone()).filter(|n| !state.trusted.contains_key(&n.id)));
    for info in nearby {
        if !seen.insert(info.id.clone()) {
            continue;
        }
        let code = state.links.get(&info.id).and_then(|l| l.code()).unwrap_or_default();
        let device = state.device(&info.id);
        let line = if device.awaiting_pair { "Waiting for phone…" } else { "Ready to pair" };
        let mut row = summary(&info.id, &info.name, &info.kind, "Nearby", line, device);
        row["pairCode"] = json!(code);
        rows.push((1, info.name.to_lowercase(), row));
    }
    for paired in state.trusted.values().cloned().collect::<Vec<_>>() {
        if !seen.insert(paired.id.clone()) {
            continue;
        }
        let line = paired.last_seen.map_or("Not nearby".into(), |date| format!("Last seen {}", crate::util::ago(date)));
        let mut row = summary(&paired.id, &paired.name, &paired.kind, "Offline", &line, state.device(&paired.id));
        row["canSyncCalls"] = json!(matches!(paired.kind.as_str(), "phone" | "tablet"));
        rows.push((2, paired.name.to_lowercase(), row));
    }
    rows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    rows.into_iter().map(|r| r.2).collect()
}

fn summary(id: &str, name: &str, kind: &str, status: &str, line: &str, device: &Device) -> Value {
    json!({
        "id": id, "name": name, "type": kind, "status": status, "online": status == "Connected", "statusLine": line,
        "battery": device.battery, "charging": device.charging, "network": device.network(), "connection": "Wi-Fi",
        "canLock": false, "canSyncCalls": false, "remoteInput": false,
        "calls": device.calls.entries.len(), "contacts": device.contacts.people.len(), "photos": device.photos.len(),
        "commands": 0, "notifications": device.notices.len(), "awaiting": device.awaiting_pair, "pairCode": "",
    })
}

fn sim_names(_id: &str, device: &Device) -> Value {
    device.sims.iter().enumerate().map(|(i, (id, (network, _)))| json!({ "id": id.to_string(), "name": format!("SIM {} ({network})", i + 1) })).collect()
}

fn notice(n: &Notice) -> Value {
    json!({
        "id": n.id, "app": n.app, "title": n.title, "body": n.text, "date": n.date, "reply": n.reply_id.is_some(),
        "dismiss": n.dismissable, "code": n.code.clone().unwrap_or_default(), "image": n.image.is_some(),
    })
}

fn thread_row(device: &Device, thread: &Thread) -> Value {
    json!({
        "id": thread.id.to_string(), "name": device.thread_title(thread), "addresses": thread.addresses,
        "snippet": thread.messages.last().map_or("", |m| m.body.as_str()), "date": thread.last_date(),
        "unread": thread.messages.iter().filter(|m| !m.read && !m.outgoing()).count(),
    })
}

fn transfer(t: &crate::device::Transfer) -> Value {
    let status = match &t.status {
        TransferStatus::Active if t.moved == 0 => "Waiting…".into(),
        TransferStatus::Active => format!("{}%", t.moved * 100 / t.total.max(1)),
        TransferStatus::Done => "Completed".into(),
        TransferStatus::Failed(reason) => reason.clone(),
    };
    json!({
        "id": t.id, "name": t.name, "status": status, "direction": if t.incoming { "incoming" } else { "outgoing" },
        "size": crate::util::file_size(t.total), "reveal": t.path.is_some() && t.status == TransferStatus::Done,
    })
}

fn detail(device: &Device, page: &str, thread: Option<&str>, online: bool, nearby: bool, drives: bool) -> Value {
    let mut info = json!({});
    if matches!(page, "Files" | "Overview") {
        info["drive"] = json!(match &device.drive {
            _ if !drives => "Turned off",
            _ if !online && device.drive != DriveState::Mounted => "Not connected",
            DriveState::Idle => "Not connected",
            DriveState::Mounting => "Mounting",
            DriveState::Mounted => "Mounted",
            DriveState::Ejected => "Ejected",
            DriveState::Failed(_) => "Failed",
        });
        if let DriveState::Failed(reason) = &device.drive {
            info["driveError"] = json!(reason);
        }
    }
    match page {
        "Overview" => {
            info["notices"] = device.notices.iter().take(3).map(notice).collect();
            info["threads"] = device.threads_by_date().into_iter().take(1).map(|t| thread_row(device, t)).collect();
            if online {
                info["phoneTime"] = json!(chrono::Local::now().format("%H:%M").to_string());
                info["clockDescription"] = json!("Local time on this computer");
                info["handsetHelp"] = json!(match device.wallpaper {
                    Some(_) => "Local time on this computer",
                    None => "To show your wallpaper here, save a copy on the phone as Pictures/Nearo/wallpaper.jpg.",
                });
                info["wallpaper"] = json!(device.wallpaper.as_ref().map_or("", |w| w.0.as_str()));
            }
            let media = device.media.clone().unwrap_or_default();
            info["media"] = json!({
                "title": media.title, "artist": media.artist, "album": media.album, "playing": media.playing,
                "volume": device.volume().unwrap_or(0.0), "canSetVolume": device.volume().is_some(),
                "position": media.position_now(), "length": media.length, "canSeek": media.can_seek,
            });
        }
        "Messages" => {
            let threads = device.threads_by_date();
            info["threads"] = threads.iter().map(|t| thread_row(device, t)).collect();
            if let Some(open) = threads.iter().find(|t| Some(t.id.to_string().as_str()) == thread).or(threads.first()) {
                info["thread"] = json!(open.id.to_string());
                info["messages"] = open.messages.iter().map(|m| json!({ "text": m.body, "out": m.outgoing(), "date": m.date, "attachments": m.attachments })).collect();
                info["defaultSIM"] = json!(device.default_sim(open).map(|s| s.to_string()));
            }
        }
        "Calls" if !nearby => {
            info["syncMessage"] = json!(device.call_message.clone().unwrap_or_default());
            info["syncing"] = json!(device.syncing_calls);
            info["needsSync"] = json!(!device.syncing_calls && device.call_message.is_none());
            let caller = |c: &crate::device::Call| {
                let known = || c.number.as_deref().and_then(|n| device.contacts.find(n)).map(|p| p.name.clone());
                c.name.clone().filter(|n| Some(n) != c.number.as_ref()).or_else(known).or(c.number.clone()).unwrap_or_else(|| "Unknown caller".into())
            };
            info["calls"] = device
                .calls
                .entries
                .iter()
                .map(|c| json!({ "caller": caller(c), "number": c.number.clone().unwrap_or_default(), "kind": c.kind.label(), "date": c.date }))
                .collect();
        }
        "Contacts" => {
            info["contacts"] = device
                .contacts
                .sorted()
                .into_iter()
                .map(|(id, c)| json!({ "id": id, "name": c.name, "numbers": c.numbers, "emails": c.emails, "photo": c.photo.is_some() }))
                .collect();
        }
        "Photos" => {
            info["loading"] = json!(device.loading_photos);
            info["photos"] = device
                .photos
                .iter()
                .map(|p| json!({ "id": p.id, "name": p.name, "album": p.folder, "size": crate::util::file_size(p.size), "modified": p.modified }))
                .collect();
        }
        "Notifications" => info["notices"] = device.notices.iter().map(notice).collect(),
        _ => {}
    }
    info
}

fn settings(app: &Arc<App>, desktop: bool) -> Value {
    let network = |state: &crate::service::State| match &state.tailscale {
        Tailscale::NotInstalled => "Not installed".to_string(),
        Tailscale::NotRunning => "Not connected".into(),
        Tailscale::Running { ip, phones } => std::iter::once(ip.clone()).chain(phones.iter().map(|p| p.0.clone())).collect::<Vec<_>>().join(" · "),
    };
    let web = app.web.address();
    let on = |key: &str, default: bool| app.prefs.bool(key, default);
    let mut state = app.state.lock();
    let mut trusted: Vec<_> = state.trusted.values().cloned().collect();
    trusted.sort_by_key(|p| p.name.to_lowercase());
    let paired: Vec<Value> = trusted
        .into_iter()
        .map(|p| {
            let error = match &state.device(&p.id).drive {
                DriveState::Failed(reason) => reason.clone(),
                _ => String::new(),
            };
            json!({
                "id": p.id, "name": p.name, "clipboard": p.clipboard, "notifications": p.notifications, "paired": p.paired,
                "driveError": error, "folder": app.receive_folder(&p.id), "customFolder": app.prefs.string(&format!("receiveFolder.{}", p.id)).is_some(),
            })
        })
        .collect();
    let name = app.identity.name.lock().clone();
    json!({
        "mac": name, "identity": app.identity.id, "fingerprint": app.identity.fingerprint,
        "port": app.identity.tcp_port.load(std::sync::atomic::Ordering::Relaxed), "version": env!("CARGO_PKG_VERSION"),
        "login": crate::desktop::opens_at_login(), "reduceMotion": on("reduceMotion", false), "copyCodes": on("copyCodes", false),
        "pauseCalls": on("pauseCalls", true), "callCard": on("callCard", true), "awayLock": on("awayLock", false),
        "tailscale": on("tailscale", true), "tailscaleStatus": network(&state), "mount": app.drives_enabled(),
        "input": format!("{:?}", app.input.access()), "wayland": crate::input::is_wayland(), "notifications": app.notifier.available(),
        "web": web.is_some(), "webDomain": web.as_ref().map_or("", |w| w.0.as_str()), "webIP": web.as_ref().map_or("", |w| w.1.as_str()),
        "webProblem": app.web.problem(), "desktop": desktop, "paired": paired,
    })
}

// MARK: Images

async fn image(app: &Arc<App>, query: &HashMap<String, String>) -> Result<Response, String> {
    let get = |key: &str| query.get(key).map_or("", String::as_str);
    let (device, id) = (get("device"), get("id"));
    let png = |bytes: Option<Vec<u8>>| bytes.map(|b| Response::new("image/png", b)).ok_or(GONE.to_string());
    let jpeg = |bytes: Option<Vec<u8>>, why: &str| bytes.map(|b| Response::new("image/jpeg", b)).ok_or(why.to_string());
    match get("kind") {
        "wallpaper" => jpeg(app.state.lock().device(device).wallpaper.as_ref().map(|w| w.1.clone()), GONE),
        "contact" => {
            let photo = app.state.lock().device(device).contacts.people.get(id).and_then(|c| c.photo.clone());
            png(photo.and_then(|p| crate::images::icon(&p)))
        }
        "notice" => png(app.state.lock().device(device).notices.iter().find(|n| n.id == id).and_then(|n| n.image.clone())),
        kind => {
            let photo = app.photo(device, id).ok_or(GONE)?;
            let bytes = if kind == "preview" { app.preview(&photo).await } else { app.thumbnail(device, &photo).await };
            jpeg(bytes, "Connect the phone drive to preview this photo.")
        }
    }
}

// MARK: Actions

async fn perform(app: &Arc<App>, action: Action, desktop: bool) -> Result<(), String> {
    let device = action.device.clone().unwrap_or_default();
    let id = action.id.clone().unwrap_or_default();
    let text = action.text.clone().unwrap_or_default();
    let when = |ok: bool| if ok { Ok(()) } else { Err(GONE.to_string()) };
    match action.name.as_str() {
        "discover" => {
            let app = app.clone();
            tokio::spawn(async move { app.announce(false, true).await });
            return Ok(());
        }
        "connect" => {
            let found = !text.is_empty() && app.add_peer(&text).await;
            return if found { Ok(()) } else { Err(format!("Couldn’t find “{text}”. Check the address.")) };
        }
        "acceptPair" | "declinePair" => return when(app.answer_pair(&id, &action.value.unwrap_or_default(), action.name == "acceptPair")),
        "setting" => return setting(app, &action, desktop).await,
        "stopWeb" => {
            // After the answer has gone out.
            let app = app.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                app.set_web_access(false).await;
            });
            return Ok(());
        }
        "copyText" if desktop => {
            app.clipboard.set(&text);
            return Ok(());
        }
        "openWeb" | "copyWeb" if desktop => {
            let link = app.web.link().ok_or("Turn on web access first.")?;
            if action.name == "openWeb" {
                crate::util::launch("xdg-open", &[&link]);
            } else {
                app.clipboard.set(&link);
            }
            return Ok(());
        }
        "callSilence" if desktop => {
            app.mute_ringer(&device);
            return Ok(());
        }
        "callDismiss" if desktop => {
            app.dismiss_card();
            return Ok(());
        }
        "ringStop" if desktop => {
            app.stop_ring();
            return Ok(());
        }
        _ => {}
    }

    let paired = app.is_paired(&device);
    match action.name.as_str() {
        "pair" if !paired || app.link(&device).is_none() => {
            app.pair(&device);
            return Ok(());
        }
        "unpair" if paired => {
            app.unpair(&device);
            return Ok(());
        }
        "downloads" => {
            crate::plugins::open_path(&app.receive_folder(&device));
            return Ok(());
        }
        "syncCalls" | "loadCalls" if paired => {
            app.sync_calls(&device, action.name == "loadCalls");
            return Ok(());
        }
        "savePhoto" => {
            let photo = app.photo(&device, &id).ok_or(GONE)?;
            return app.save_photo(&device, &photo).await.map(|_| ());
        }
        "reveal" => {
            let path = app.state.lock().transfers.iter().find(|t| t.id == id && t.status == TransferStatus::Done).and_then(|t| t.path.clone());
            crate::plugins::reveal(&path.ok_or(GONE)?);
            return Ok(());
        }
        "chooseFolder" if desktop && paired => {
            let ui = app.ui.get().ok_or("No window to ask in.")?;
            if let Some(folder) = ui.pick_folder(app.receive_folder(&device)).await {
                app.prefs.set(&format!("receiveFolder.{device}"), folder.to_string_lossy().into_owned());
            }
            return Ok(());
        }
        "resetFolder" if desktop && paired => {
            app.prefs.remove(&format!("receiveFolder.{device}"));
            return Ok(());
        }
        _ => {}
    }

    let link = app.link(&device).ok_or("This device is offline.")?;
    match action.name.as_str() {
        "ring" => when(app.request(&device, "kdeconnect.findmyphone.request", json!({}))),
        "ping" => when(app.request(&device, "kdeconnect.ping", json!({}))),
        "lock" => when(app.request(&device, "kdeconnect.lock.request", json!({ "setLocked": true }))),
        "clipboard" => match app.send_clipboard(&device, &text) {
            true => Ok(()),
            false => Err("Turn on clipboard sharing for this device in Settings.".into()),
        },
        "sendClipboard" if desktop => {
            let text = app.clipboard.get().await.ok_or("There’s no text on the clipboard.")?;
            match app.send_clipboard(&device, &text) {
                true => Ok(()),
                false => Err("Turn on clipboard sharing for this device in Settings.".into()),
            }
        }
        "sendFiles" => {
            let ui = app.ui.get().ok_or("No window to choose files in.")?;
            let files = ui.pick_files(link.name()).await;
            if files.is_empty() {
                return Ok(());
            }
            when(app.send_files(&device, files))
        }
        "sendPaths" if desktop => match app.send_files(&device, action.paths.iter().map(Into::into).collect()) {
            true => Ok(()),
            false => Err("Nearo can send files, but not folders.".into()),
        },
        "remoteInput" if desktop => when(app.remote_input(&device, action.input.unwrap_or_else(|| json!({})))),
        "refreshContacts" => when(app.request(&device, "kdeconnect.contacts.request_all_uids_timestamps", json!({}))),
        "refreshMessages" => when(app.request(&device, "kdeconnect.sms.request_conversations", json!({}))),
        "refreshPhotos" => {
            if app.state.lock().device(&device).mounts.is_empty() {
                return Err("Mount the phone drive in Files to refresh photos.".into());
            }
            app.scan_photos(&device);
            Ok(())
        }
        "openThread" | "earlier" => {
            let thread = id.parse().map_err(|_| GONE)?;
            app.load_thread(&device, thread, action.name == "earlier");
            Ok(())
        }
        "sms" => {
            let thread: Option<i64> = id.parse().ok();
            let known = thread.and_then(|t| app.state.lock().device(&device).threads.get(&t).map(|t| t.addresses.clone()));
            if !id.is_empty() && known.is_none() {
                return Err(GONE.into());
            }
            let to: Vec<String> = known.unwrap_or(action.addresses).into_iter().filter(|a| !a.trim().is_empty()).collect();
            if text.trim().is_empty() || to.is_empty() || to.len() > 100 {
                return Err("Enter a recipient and a message.".into());
            }
            when(app.send_sms(&device, thread, &to, &text, action.sim.and_then(|s| s.parse().ok())))
        }
        "dismiss" => {
            app.dismiss_notice(&device, &id);
            Ok(())
        }
        "reply" => when(!text.is_empty() && app.reply(&device, &id, &text)),
        "clear" => {
            let ids: Vec<String> = app.state.lock().device(&device).notices.iter().filter(|n| n.dismissable).map(|n| n.id.clone()).collect();
            for id in ids {
                app.dismiss_notice(&device, &id);
            }
            Ok(())
        }
        "mount" => {
            if app.drives_enabled() {
                app.mount(&device);
            } else {
                app.set_drives(true);
            }
            Ok(())
        }
        "eject" => {
            app.eject(&device, DriveState::Ejected);
            Ok(())
        }
        "finder" => {
            let mount = app.state.lock().device(&device).mounts.first().cloned().ok_or(GONE)?;
            crate::plugins::open_path(&mount);
            Ok(())
        }
        "run" | "deleteCommand" | "duplicateCommand" => {
            let command = app.commands.all().into_iter().find(|c| c.id == id).ok_or(GONE)?;
            match action.name.as_str() {
                "run" => app.run_command(&id, Some(link)),
                "deleteCommand" => app.edit_commands(|list| list.retain(|c| c.id != id)),
                _ => app.edit_commands(|list| {
                    list.push(crate::commands::Command { id: crate::util::token(16), name: format!("{} copy", command.name), command: command.command })
                }),
            }
            Ok(())
        }
        "saveCommand" => {
            let code = action.value.unwrap_or_default();
            if code.trim().is_empty() || text.trim().is_empty() {
                return Err("Enter a name and a command.".into());
            }
            app.edit_commands(|list| match list.iter_mut().find(|c| c.id == id) {
                Some(command) => (command.name, command.command) = (text, code),
                None => list.push(crate::commands::Command { id: crate::util::token(16), name: text, command: code }),
            });
            Ok(())
        }
        "playPause" => Ok(app.media_action(&device, "PlayPause")),
        "next" => Ok(app.media_action(&device, "Next")),
        "previous" => Ok(app.media_action(&device, "Previous")),
        "seek" => Ok(app.seek_phone(&device, text.parse().map_err(|_| GONE)?)),
        "volume" => {
            let level: f64 = text.parse().ok().filter(|l| (0.0..=1.0).contains(l)).ok_or(GONE)?;
            Ok(app.set_phone_volume(&device, level))
        }
        _ => Err("Action unavailable.".into()),
    }
}

async fn setting(app: &Arc<App>, action: &Action, desktop: bool) -> Result<(), String> {
    let value = action.value.as_deref().unwrap_or_default();
    let on = value == "true";
    let device = action.device.as_deref().unwrap_or_default();
    match action.id.as_deref().unwrap_or_default() {
        "mac" => app.rename(action.text.as_deref().unwrap_or_default()),
        "appearance" if matches!(value, "system" | "light" | "dark") => app.prefs.set("appearance", value),
        "theme" if crate::theme::THEMES.iter().any(|t| t.0 == value) => app.prefs.set("theme", value),
        "login" => crate::desktop::set_open_at_login(on).map_err(|e| format!("Couldn’t change it: {e}"))?,
        key @ ("reduceMotion" | "copyCodes" | "pauseCalls" | "callCard" | "awayLock") => app.prefs.set(key, on),
        "tailscale" => {
            app.prefs.set("tailscale", on);
            let app = app.clone();
            tokio::spawn(async move { app.refresh_tailscale().await });
        }
        "mount" => app.set_drives(on),
        "webAccess" if desktop => app.set_web_access(on).await,
        "notificationsPermission" => {
            if !crate::util::launch("gnome-control-center", &["notifications"]) {
                return Err("Open your desktop’s notification settings and look for Nearo.".into());
            }
        }
        "accessibilityPermission" => app.request_input_access(),
        "pointer" => app.point(|_, _| (0.5, 0.5)),
        "deviceClipboard" => app.set_sync(device, Some(on), None),
        "deviceNotifications" => app.set_sync(device, None, Some(on)),
        _ => return Err("Unknown setting.".into()),
    }
    app.touch();
    Ok(())
}
