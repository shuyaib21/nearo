//! Windows, tray icon and dialogs.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tauri::menu::{Menu, MenuBuilder, MenuItemBuilder, SubmenuBuilder};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, DragDropEvent, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use crate::link::Pairing;
use crate::service::App;

pub struct Ui {
    handle: AppHandle,
    /// What the tray menu shows, so it's only rebuilt when that changes.
    menu: parking_lot::Mutex<String>,
}

static APP: OnceLock<Arc<App>> = OnceLock::new();

const SCHEME: &str = "nearo";

/// A new window, with the web view's own storage kept in Nearo's folder.
fn window<'a>(handle: &'a AppHandle, label: &str, url: WebviewUrl) -> WebviewWindowBuilder<'a, tauri::Wry, AppHandle> {
    WebviewWindowBuilder::new(handle, label, url).data_directory(crate::paths::data().join("web"))
}

/// Runs until the user quits.
pub fn run(app: Arc<App>, runtime: &tokio::runtime::Handle, hidden: bool, files: Vec<PathBuf>) {
    let _ = APP.set(app.clone());
    let (starting, scheme_app, scheme_runtime) = (app.clone(), app.clone(), runtime.clone());
    let runtime = runtime.clone();
    let built = tauri::Builder::default()
        // The windows load everything through this; nothing listens on the network for them.
        .register_asynchronous_uri_scheme_protocol(SCHEME, move |_, request, responder| {
            let app = scheme_app.clone();
            scheme_runtime.spawn(async move { responder.respond(serve(&app, request).await) });
        })
        .setup(move |tauri| {
            let ui = Ui { handle: tauri.handle().clone(), menu: Default::default() };
            if let Err(error) = ui.create_tray() {
                crate::log!("[Tray] {error}");
            }
            let _ = starting.ui.set(ui);
            if !hidden {
                starting.ui.get().unwrap().open(None, None);
            }
            let app = starting.clone();
            runtime.spawn(async move {
                app.clone().start().await;
                if !files.is_empty() {
                    // Give a paired phone a moment to connect.
                    for _ in 0..40 {
                        if app.state.lock().primary().is_some() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                    app.send_from_outside(files, None);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                main_window_event(window, event);
            }
        })
        .build(tauri::generate_context!());
    match built {
        Ok(tauri) => tauri.run(|_, event| {
            // Closing the window leaves Nearo in the tray.
            if let tauri::RunEvent::ExitRequested { api, code: None, .. } = event {
                api.prevent_exit();
            }
        }),
        Err(error) => {
            eprintln!("nearo: could not start: {error}");
            std::process::exit(1);
        }
    }
}

fn main_window_event(window: &tauri::Window, event: &WindowEvent) {
    let script = |script: String| {
        if let Some(view) = window.get_webview_window("main") {
            let _ = view.eval(&script);
        }
    };
    match event {
        WindowEvent::DragDrop(DragDropEvent::Enter { .. }) => script("nearoDrag(true)".into()),
        WindowEvent::DragDrop(DragDropEvent::Leave) => script("nearoDrag(false)".into()),
        WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) => script(format!("nearoDrag(false);nearoDrop({})", json!(paths))),
        WindowEvent::CloseRequested { .. } => {
            let size = window.inner_size().ok().zip(window.scale_factor().ok()).map(|(s, f)| s.to_logical::<f64>(f));
            if let (Some(app), Some(size)) = (APP.get(), size) {
                app.prefs.set("window", json!([size.width, size.height, window.is_maximized().unwrap_or(false)]));
            }
        }
        _ => {}
    }
}

/// Answers the app's own windows.
async fn serve(app: &Arc<App>, request: tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    let uri = request.uri().clone();
    let (path, query) = crate::web::split_target(uri.path_and_query().map_or("/", |p| p.as_str()));
    let request = crate::api::Request { method: request.method().to_string(), path, query, headers: Default::default(), body: request.into_body() };
    let response = match (request.method.as_str(), crate::api::resource(&request.path, true)) {
        ("GET", Some(resource)) => resource,
        ("GET", None) if request.path == "/api/call" => crate::api::Response::json(&app.calls.card().unwrap_or(Value::Null)),
        _ => crate::api::handle(app, &request, true).await,
    };
    tauri::http::Response::builder()
        .status(response.status)
        .header("Content-Type", response.mime)
        .header("Cache-Control", "no-store")
        .header("Content-Security-Policy", crate::api::POLICY)
        .body(response.body)
        .unwrap_or_default()
}

fn address(path: &str) -> WebviewUrl {
    WebviewUrl::CustomProtocol(format!("{SCHEME}://localhost{path}").parse().expect("a valid address"))
}

impl Ui {
    /// GTK may only be used from the main thread.
    fn on_main(&self, work: impl FnOnce(&AppHandle) + Send + 'static) {
        let handle = self.handle.clone();
        let _ = self.handle.run_on_main_thread(move || work(&handle));
    }

    // MARK: Main window

    /// Shows the window, optionally at a page: (page, device, notification to reply to).
    pub fn open(&self, target: Option<(&str, &str, Option<&str>)>, focus: Option<String>) {
        let target = target.map(|(page, device, reply)| json!([page, device, reply]));
        self.on_main(move |handle| {
            let window = match handle.get_webview_window("main") {
                Some(window) => {
                    if let Some(target) = target {
                        let _ = window.eval(&format!("nearoOpen(...{target})"));
                    }
                    window
                }
                None => match main_window(handle, target) {
                    Ok(window) => window,
                    Err(error) => return crate::log!("[Window] {error}"),
                },
            };
            let _ = window.unminimize();
            let _ = window.show();
            if let Ok(gtk_window) = window.gtk_window() {
                use gtk::prelude::GtkWindowExt;
                if let Some(token) = focus {
                    gtk_window.set_startup_id(&token);
                }
                gtk_window.present();
            }
        });
    }

    /// Tells the open window and the tray that something changed.
    pub fn refresh(&self, app: &Arc<App>) {
        let title = tooltip(app);
        let signature = tray_signature(app);
        let changed = {
            let mut menu = self.menu.lock();
            let changed = *menu != signature;
            *menu = signature;
            changed
        };
        let app = app.clone();
        self.on_main(move |handle| {
            if let Some(window) = handle.get_webview_window("main") {
                let _ = window.eval("window.nearoRefresh?.()");
            }
            if !changed {
                return;
            }
            if let Some(tray) = handle.tray_by_id("nearo") {
                if let Ok(menu) = tray_menu(handle, &app) {
                    let _ = tray.set_menu(Some(menu));
                }
                let _ = tray.set_tooltip(Some(&title));
                let _ = tray.set_icon(Some(tray_icon(app.state.lock().primary().is_some())));
            }
        });
    }

    // MARK: Tray

    fn create_tray(&self) -> tauri::Result<()> {
        let app = APP.get().expect("set before the interface starts");
        TrayIconBuilder::with_id("nearo")
            .icon(tray_icon(false))
            .tooltip("Nearo")
            .menu(&tray_menu(&self.handle, app)?)
            .on_menu_event(|_, event| {
                if let Some(app) = APP.get() {
                    app.tray_action(event.id().as_ref());
                }
            })
            .build(&self.handle)?;
        Ok(())
    }

    // MARK: Dialogs

    pub async fn pick_files(&self, device: &str) -> Vec<PathBuf> {
        let dialog = rfd::AsyncFileDialog::new().set_title(format!("Send to {device}"));
        let files = self.ask(move || dialog.pick_files()).await.flatten();
        files.unwrap_or_default().iter().map(|f| f.path().to_path_buf()).collect()
    }

    pub async fn pick_folder(&self, start: PathBuf) -> Option<PathBuf> {
        let dialog = rfd::AsyncFileDialog::new().set_title("Save received files in").set_directory(start);
        self.ask(move || dialog.pick_folder()).await.flatten().map(|f| f.path().to_path_buf())
    }

    async fn ask<T: Send + 'static, F: std::future::Future<Output = T> + Send + 'static>(&self, open: impl FnOnce() -> F + Send + 'static) -> Option<T> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.on_main(move |_| {
            let _ = sender.send(open());
        });
        Some(receiver.await.ok()?.await)
    }

    // MARK: Small windows

    /// The floating card at the top right while the phone rings or a call is on.
    pub fn call_card(&self, card: Option<&Value>) {
        let card = card.cloned();
        self.on_main(move |handle| {
            // One window per phase, since they differ in size.
            let phase = card.as_ref().map(|c| if c["phase"] == "talking" { "call-pill" } else { "call-card" });
            for label in ["call-pill", "call-card"].into_iter().filter(|l| Some(*l) != phase) {
                if let Some(window) = handle.get_webview_window(label) {
                    let _ = window.destroy();
                }
            }
            let (Some(card), Some(label)) = (card, phase) else { return };
            let (width, height) = if label == "call-pill" { (260.0, 72.0) } else { (300.0, 310.0) };
            let window = handle.get_webview_window(label).or_else(|| {
                let builder = window(handle, label, address("/call"));
                let builder = builder.title("Nearo call").inner_size(width, height).max_inner_size(width, height).decorations(false).transparent(true).shadow(false);
                builder.always_on_top(true).skip_taskbar(true).focused(false).visible(false).build().ok()
            });
            let Some(window) = window else { return };
            if let Ok(Some(monitor)) = window.primary_monitor() {
                // Below the top bar, where notifications appear. Wayland ignores this.
                let area = monitor.size().to_logical::<f64>(monitor.scale_factor());
                let origin = monitor.position().to_logical::<f64>(monitor.scale_factor());
                let _ = window.set_position(tauri::LogicalPosition::new(origin.x + area.width - width - 16.0, origin.y + 44.0));
            }
            let _ = window.show();
            let _ = window.eval(&format!("window.nearoCall?.({card})"));
        });
    }

    /// "Ringing this computer", with a Stop button.
    pub fn ringing(&self, from: Option<&str>) {
        let from = from.map(str::to_owned);
        self.on_main(move |handle| {
            if let Some(window) = handle.get_webview_window("ring") {
                let _ = window.destroy();
            }
            let Some(from) = from else { return };
            let path = format!("/ring?name={}", percent(&from));
            let window = window(handle, "ring", address(&path)).title("Nearo").inner_size(380.0, 270.0).resizable(false).always_on_top(true).center().build();
            if let Ok(window) = window {
                let _ = window.set_focus();
                // Closing it any other way stops the sound too.
                window.on_window_event(|event| {
                    if let (WindowEvent::CloseRequested { .. }, Some(app)) = (event, APP.get()) {
                        app.stop_ring();
                    }
                });
            }
        });
    }

    pub fn screen_ratio(&self) -> f64 {
        let monitor = self.handle.primary_monitor().ok().flatten();
        monitor.map_or(1.6, |m| f64::from(m.size().width) / f64::from(m.size().height.max(1)))
    }

    pub fn quit(&self) {
        self.handle.exit(0);
    }
}

fn main_window(handle: &AppHandle, target: Option<Value>) -> tauri::Result<WebviewWindow> {
    let query = target.map(|t| format!("?open={}", percent(&t.to_string()))).unwrap_or_default();
    let saved = APP.get().and_then(|app| app.prefs.get("window")).unwrap_or_default();
    let side = |index: usize, default: f64, least: f64| saved[index].as_f64().unwrap_or(default).clamp(least, 8000.0);
    let window = window(handle, "main", address(&format!("/{query}#desktop")))
        .title("Nearo")
        .inner_size(side(0, 1080.0, 480.0), side(1, 740.0, 400.0))
        .min_inner_size(480.0, 400.0)
        .maximized(saved[2] == true)
        .center()
        .on_navigation(|url| {
            // Mail links and anything else outside the app open in their own program.
            let inside = url.scheme() == SCHEME;
            if !inside && matches!(url.scheme(), "http" | "https" | "mailto") {
                crate::util::launch("xdg-open", &[url.as_str()]);
            }
            inside
        })
        .build()?;
    window.with_webview(|view| {
        use webkit2gtk::glib::prelude::ObjectExt;
        use webkit2gtk::{PermissionRequestExt, PointerLockPermissionRequest, WebViewExt};
        // Remote Input holds the pointer inside the window.
        view.inner().connect_permission_request(|_, request| {
            let pointer = request.is::<PointerLockPermissionRequest>();
            if pointer {
                request.allow();
            }
            pointer
        });
    })?;
    Ok(window)
}

fn percent(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn tray_icon(connected: bool) -> tauri::image::Image<'static> {
    let mut image = image::load_from_memory(include_bytes!("../icons/64.png")).expect("the icon is built in").to_rgba8();
    if !connected {
        for pixel in image.pixels_mut() {
            let [r, g, b, a] = pixel.0;
            // Light enough for a dark bar, dark enough for a light one.
            let grey = ((u32::from(r) * 3 + u32::from(g) * 5 + u32::from(b) * 2) / 10) as u8;
            let grey = 95 + grey / 2 + grey / 8;
            pixel.0 = [grey, grey, grey, a];
        }
    }
    let (width, height) = image.dimensions();
    tauri::image::Image::new_owned(image.into_raw(), width, height)
}

fn status_line(app: &App, link: &crate::link::Link) -> String {
    let battery = app.state.lock().device(link.id()).battery;
    battery.map_or_else(|| link.name().to_string(), |b| format!("{} · {b}%", link.name()))
}

fn tooltip(app: &App) -> String {
    let primary = app.state.lock().primary();
    primary.map_or("Nearo: no phone connected".into(), |link| format!("Nearo: {}", status_line(app, &link)))
}

/// Everything the menu shows, as text.
fn tray_signature(app: &App) -> String {
    let lines = status_lines(app);
    let web = app.web.link().is_some();
    let mut state = app.state.lock();
    let primary = state.primary();
    let media = primary.as_ref().and_then(|l| state.device(l.id()).media.clone()).map(|m| (m.title, m.playing));
    let request = state.pair_request().map(|l| (l.id().to_string(), l.code()));
    format!("{lines:?}{:?}{media:?}{request:?}{web}", primary.map(|l| l.id().to_string()))
}

fn status_lines(app: &App) -> Vec<(String, String)> {
    let links = app.state.lock().connected();
    links.iter().map(|l| (l.id().to_string(), status_line(app, l))).collect()
}

fn tray_menu(handle: &AppHandle, app: &Arc<App>) -> tauri::Result<Menu<tauri::Wry>> {
    // Underscores would mark a keyboard shortcut.
    let item = |id: &str, title: &str| MenuItemBuilder::with_id(id, title.replace('&', "&&")).build(handle);
    let lines = status_lines(app);
    let (primary, media, request, can_lock) = {
        let mut state = app.state.lock();
        let primary = state.primary();
        let media = primary.as_ref().and_then(|l| state.device(l.id()).media.clone()).filter(|m| !m.title.is_empty());
        let request = state.pair_request().filter(|l| l.pairing() == Pairing::RequestedByPeer).map(|l| (l.name().to_string(), l.code().unwrap_or_default()));
        let can_lock = primary.as_ref().is_some_and(|l| l.info().accepts("kdeconnect.lock.request"));
        (primary, media, request, can_lock)
    };
    let mut menu = MenuBuilder::new(handle);
    if let Some((name, code)) = request {
        menu = menu.item(&item("open:Overview", &format!("{name} wants to pair: {code}"))?).item(&item("accept", "Accept")?).item(&item("decline", "Decline")?).separator();
    }
    match &primary {
        Some(link) => {
            menu = menu.item(&item("open:Overview", &status_line(app, link))?);
            menu = menu.item(&item("ring", "Ring Phone")?).item(&item("clipboard", "Send Clipboard")?).item(&item("files", "Send Files…")?);
            if can_lock {
                menu = menu.item(&item("lock", "Lock Device")?);
            }
            if let Some(media) = media {
                let title = crate::plugins::shorten(&media.title, 32);
                let play = if media.playing { "Pause" } else { "Play" };
                let submenu = SubmenuBuilder::new(handle, title.replace('&', "&&"));
                menu = menu.item(&submenu.item(&item("media:PlayPause", play)?).item(&item("media:Next", "Next")?).item(&item("media:Previous", "Previous")?).build()?);
            }
            if lines.len() > 1 {
                let mut devices = SubmenuBuilder::new(handle, "Switch Device");
                for (id, line) in &lines {
                    let mark = if id == link.id() { "✓ " } else { "" };
                    devices = devices.item(&item(&format!("device:{id}"), &format!("{mark}{line}"))?);
                }
                menu = menu.item(&devices.build()?);
            }
        }
        None => menu = menu.item(&MenuItemBuilder::with_id("none", "No phone connected").enabled(false).build(handle)?),
    }
    menu = menu.separator().item(&item("open", "Open Nearo")?);
    if app.web.link().is_some() {
        menu = menu.item(&item("web", "Open Nearo on Web")?);
    }
    menu.item(&item("open:Settings", "Settings")?).separator().item(&item("quit", "Quit Nearo")?).build()
}

impl App {
    fn tray_action(self: &Arc<Self>, id: &str) {
        let Some(ui) = self.ui.get() else { return };
        let device = self.state.lock().primary().map(|l| l.id().to_string()).unwrap_or_default();
        let (action, argument) = id.split_once(':').unwrap_or((id, ""));
        let app = self.clone();
        let runtime = tauri::async_runtime::handle();
        match action {
            "open" if argument.is_empty() => ui.open(None, None),
            "open" => ui.open(Some((argument, &device, None)), None),
            "accept" | "decline" => {
                let request = self.state.lock().pair_request().map(|l| (l.id().to_string(), l.fingerprint.clone()));
                if let Some((id, fingerprint)) = request {
                    let accept = action == "accept";
                    runtime.spawn(async move { app.answer_pair(&id, &fingerprint, accept) });
                }
            }
            "ring" => {
                self.request(&device, "kdeconnect.findmyphone.request", json!({}));
            }
            "lock" => {
                self.request(&device, "kdeconnect.lock.request", json!({ "setLocked": true }));
            }
            "clipboard" => {
                runtime.spawn(async move {
                    if let Some(text) = app.clipboard.get().await {
                        app.send_clipboard(&device, &text);
                    }
                });
            }
            "files" => {
                runtime.spawn(async move {
                    let (Some(ui), Some(link)) = (app.ui.get(), app.link(&device)) else { return };
                    let files = ui.pick_files(link.name()).await;
                    app.send_files(&device, files);
                });
            }
            "media" => self.media_action(&device, argument),
            "device" => {
                self.state.lock().selected = Some(argument.into());
                self.touch();
            }
            "web" => {
                if let Some(link) = self.web.link() {
                    crate::util::launch("xdg-open", &[&link]);
                }
            }
            "quit" => {
                runtime.spawn(async move { app.quit().await });
            }
            _ => {}
        }
    }

    /// Files from the file manager or the command line.
    pub fn send_from_outside(self: &Arc<Self>, files: Vec<PathBuf>, device: Option<String>) {
        use crate::notify::{Context, Toast};
        let target = device.or_else(|| self.state.lock().primary().map(|l| l.id().to_string()));
        let name = target.as_deref().and_then(|id| self.link(id)).map(|l| l.name().to_string());
        let count = files.len();
        let toast = match (target, name) {
            (Some(id), Some(name)) if self.send_files(&id, files) => {
                let what = if count == 1 { "1 file".to_string() } else { format!("{count} files") };
                Toast::new("sending", format!("Sending to {name}"), what, Context::Plain)
            }
            (_, Some(_)) => Toast::new("sending", "Nothing to send", "Nearo can send files, but not folders.", Context::Plain),
            _ => Toast::new("sending", "No phone connected", "Open KDE Connect on your phone and try again.", Context::Plain),
        };
        self.notifier.post(toast);
    }

    /// Leaves nothing mounted behind.
    pub async fn quit(&self) {
        let mounts: Vec<PathBuf> = {
            let mut state = self.state.lock();
            for link in state.links.values() {
                link.close();
            }
            state.devices.values_mut().flat_map(|d| std::mem::take(&mut d.mounts)).collect()
        };
        self.stop_ring();
        crate::drive::release(&mounts).await;
        self.stop_mdns();
        crate::status::write(self);
        let _ = std::fs::remove_file(crate::paths::socket());
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if let Some(ui) = self.ui.get() {
            ui.quit();
        }
    }
}

// MARK: Open at login

pub fn opens_at_login() -> bool {
    crate::paths::autostart().is_file()
}

pub fn set_open_at_login(on: bool) -> std::io::Result<()> {
    let file = crate::paths::autostart();
    if !on {
        return if file.exists() { std::fs::remove_file(file) } else { Ok(()) };
    }
    // TryExec makes the desktop skip the entry once Nearo is uninstalled.
    let entry = "[Desktop Entry]\nType=Application\nName=Nearo\nComment=Connect your Android phone\nExec=nearo --hidden\nTryExec=/usr/bin/nearo\nIcon=nearo\nX-GNOME-Autostart-enabled=true\nX-GNOME-Autostart-Delay=5\n";
    std::fs::create_dir_all(file.parent().unwrap_or(&file))?;
    std::fs::write(file, entry)
}
