//! Nearo for Linux: your Android phone, on your desktop.

mod api;
mod audio;
mod battery;
mod bus;
mod calls;
mod clipboard;
mod codes;
mod commands;
mod contacts;
mod desktop;
mod device;
mod discovery;
mod drive;
mod identity;
mod images;
mod input;
mod link;
mod mpris;
mod notify;
mod packet;
mod paths;
mod payload;
mod photos;
mod plugins;
mod pointer;
mod prefs;
mod service;
mod status;
mod theme;
mod tls;
mod util;
mod web;

use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};

const USAGE: &str = "\
Nearo connects your Android phone to this computer.

Usage:
  nearo                              Open Nearo
  nearo --hidden                     Start in the tray
  nearo --send [--device ID] FILE…   Send files to the connected phone
  nearo widget-status --json         Print device status for scripts and widgets
  nearo --quit                       Quit the running app
  nearo --version
";

enum Launch {
    Open { hidden: bool },
    Send { device: Option<String>, files: Vec<PathBuf> },
    Quit,
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let launch = match words.as_slice() {
        [] => Launch::Open { hidden: false },
        ["--hidden"] => Launch::Open { hidden: true },
        ["--quit"] => Launch::Quit,
        ["--send", rest @ ..] if !rest.is_empty() => {
            let (device, files) = match rest {
                ["--device", id, files @ ..] => (Some(id.to_string()), files),
                files => (None, files),
            };
            let files: Vec<PathBuf> = files.iter().filter_map(|f| std::fs::canonicalize(f).ok()).collect();
            if files.is_empty() {
                eprintln!("nearo: no such file");
                std::process::exit(1);
            }
            Launch::Send { device, files }
        }
        ["widget-status", "--json"] => return println!("{}", status::report()),
        ["--version" | "-V"] => return println!("nearo {}", env!("CARGO_PKG_VERSION")),
        ["--help" | "-h"] => return print!("{USAGE}"),
        _ => {
            eprint!("{USAGE}");
            std::process::exit(64);
        }
    };

    // One Nearo per user: a second start talks to the first.
    let message = match &launch {
        Launch::Open { hidden: false } => json!({ "do": "show", "focus": std::env::var("XDG_ACTIVATION_TOKEN").ok() }),
        Launch::Open { hidden: true } => json!({ "do": "nothing" }),
        Launch::Send { device, files } => json!({ "do": "send", "device": device, "files": files }),
        Launch::Quit => json!({ "do": "quit" }),
    };
    if let Ok(mut running) = UnixStream::connect(paths::socket()) {
        if let Err(error) = writeln!(running, "{message}") {
            eprintln!("nearo: {error}");
            std::process::exit(1);
        }
        return;
    }
    let (hidden, files) = match launch {
        Launch::Open { hidden } => (hidden, Vec::new()),
        Launch::Send { files, .. } => (true, files),
        Launch::Quit => return,
    };

    work_around_nvidia();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(3).enable_all().build().expect("could not start the async runtime");
    tauri::async_runtime::set(runtime.handle().clone());
    let app = match service::App::new() {
        Ok(app) => app,
        Err(error) => {
            eprintln!("nearo: could not start: {error}");
            std::process::exit(1);
        }
    };
    runtime.spawn(listen(app.clone()));
    runtime.spawn(quit_on_signal(app.clone()));
    desktop::run(app, runtime.handle(), hidden, files);
}

/// WebKitGTK shows an empty window with NVIDIA's own driver unless these are set.
fn work_around_nvidia() {
    if std::path::Path::new("/proc/driver/nvidia/version").exists() {
        for variable in ["WEBKIT_DISABLE_DMABUF_RENDERER", "__NV_DISABLE_EXPLICIT_SYNC"] {
            if std::env::var_os(variable).is_none() {
                std::env::set_var(variable, "1");
            }
        }
    }
}

/// Takes requests from later starts of the program.
async fn listen(app: Arc<service::App>) {
    let path = paths::socket();
    let _ = std::fs::remove_file(&path);
    let _ = path.parent().map(std::fs::create_dir_all);
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => return log!("[Nearo] No control socket: {error}"),
    };
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    while let Ok((stream, _)) = listener.accept().await {
        let app = app.clone();
        tokio::spawn(async move {
            let mut line = String::new();
            let _ = BufReader::new(stream).read_line(&mut line).await;
            let message: Value = serde_json::from_str(&line).unwrap_or_default();
            match message["do"].as_str() {
                Some("show") => {
                    if let Some(ui) = app.ui.get() {
                        ui.open(None, message["focus"].as_str().map(str::to_owned));
                    }
                }
                Some("send") => {
                    let files = message["files"].as_array().into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from).collect();
                    app.send_from_outside(files, message["device"].as_str().map(str::to_owned));
                }
                Some("quit") => app.quit().await,
                _ => {}
            }
        });
    }
}

async fn quit_on_signal(app: Arc<service::App>) {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut terminate), Ok(mut interrupt)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else { return };
    tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} }
    app.quit().await;
}
