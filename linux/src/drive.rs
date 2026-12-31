//! The phone's storage as a folder, mounted over SFTP with sshfs.
//!
//! The Mac app has to run its own NFS server for this; Linux can mount SFTP
//! directly, so the file manager and every other program just see files.

use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

use crate::device::DriveState;
use crate::link::Link;
use crate::packet::Packet;
use crate::service::App;

struct Login {
    host: String,
    port: u16,
    user: String,
    password: String,
    /// Shared storage: path and display name.
    volumes: Vec<(String, String)>,
}

type Waiters = HashMap<String, oneshot::Sender<Result<Login, String>>>;
static WAITING: LazyLock<Mutex<Waiters>> = LazyLock::new(Mutex::default);

impl App {
    pub fn drives_enabled(&self) -> bool {
        self.prefs.bool("mount", true)
    }

    pub fn drive_connected(self: &Arc<Self>, device: &str) {
        let (offers, drive) = {
            let mut state = self.state.lock();
            // Other computers can connect too, but share no storage.
            let offers = state.link(device).is_some_and(|l| l.info().accepts("kdeconnect.sftp.request"));
            (offers, state.device(device).drive.clone())
        };
        if offers && self.drives_enabled() && !matches!(drive, DriveState::Mounted | DriveState::Mounting) {
            self.mount(device);
        }
    }

    /// The drive outlives a short drop, so a phone changing networks keeps it.
    pub fn drive_disconnected(self: &Arc<Self>, device: &str) {
        let (app, device) = (self.clone(), device.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            if !app.is_connected(&device) {
                app.unmount(&device, DriveState::Idle).await;
            }
        });
    }

    pub fn drive_forget(self: &Arc<Self>, device: &str) {
        let mounts = std::mem::take(&mut self.state.lock().device(device).mounts);
        tokio::spawn(async move { release(&mounts).await });
    }

    pub fn set_drives(self: &Arc<Self>, on: bool) {
        self.prefs.set("mount", on);
        let devices: Vec<String> = self.state.lock().connected().iter().map(|l| l.id().to_string()).collect();
        for device in devices {
            if on {
                self.mount(&device);
            } else {
                self.eject(&device, DriveState::Idle);
            }
        }
        self.touch();
    }

    pub fn eject(self: &Arc<Self>, device: &str, state: DriveState) {
        let (app, device) = (self.clone(), device.to_string());
        tokio::spawn(async move { app.unmount(&device, state).await });
    }

    async fn unmount(&self, device: &str, next: DriveState) {
        let mounts = {
            let mut state = self.state.lock();
            let device = state.device(device);
            device.drive = next;
            std::mem::take(&mut device.mounts)
        };
        self.touch();
        release(&mounts).await;
    }

    pub fn on_sftp(&self, link: &Arc<Link>, packet: &Packet) {
        let answer = if let Some(message) = packet.text("errorMessage") {
            Err(message.to_string())
        } else if let (Some(user), Some(password)) = (packet.text("user"), packet.text("password")) {
            let mut paths = packet.strings("multiPaths");
            if paths.is_empty() {
                paths.push(packet.text("path").unwrap_or("/").into());
            }
            let names = packet.strings("pathNames");
            let volumes = paths.into_iter().enumerate().map(|(i, path)| {
                let name = names.get(i).cloned().unwrap_or_else(|| path.rsplit('/').next().unwrap_or("Storage").into());
                (path, name)
            });
            Ok(Login {
                // The address this connection uses: the one the phone reports
                // may be on a network this computer can't reach.
                host: link.host.clone(),
                port: u16::try_from(packet.int("port", 0)).unwrap_or(0),
                user: user.into(),
                password: password.into(),
                volumes: volumes.collect(),
            })
        } else {
            return; // Only says that the server is running.
        };
        if let Some(waiter) = WAITING.lock().remove(link.id()) {
            let _ = waiter.send(answer);
        }
    }

    async fn login(&self, device: &str) -> Result<Login, String> {
        let (sender, receiver) = oneshot::channel();
        WAITING.lock().insert(device.into(), sender);
        if !self.request(device, "kdeconnect.sftp.request", json!({ "startBrowsing": true })) {
            return Err("The phone isn’t connected.".into());
        }
        match tokio::time::timeout(Duration::from_secs(15), receiver).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err("The phone was asked again.".into()),
            Err(_) => {
                WAITING.lock().remove(device);
                Err("The phone didn’t start its file server. Check that KDE Connect’s “Filesystem expose” plugin is on.".into())
            }
        }
    }

    pub fn mount(self: &Arc<Self>, device: &str) {
        {
            let mut state = self.state.lock();
            let known = state.device(device);
            if matches!(known.drive, DriveState::Mounting | DriveState::Mounted) {
                return;
            }
            known.drive = DriveState::Mounting;
        }
        self.touch();
        let (app, device) = (self.clone(), device.to_string());
        tokio::spawn(async move {
            let result = app.mount_volumes(&device).await;
            let wanted = {
                let mut state = app.state.lock();
                let known = state.device(&device);
                // It may have been ejected, or the phone may have left, meanwhile.
                let wanted = known.drive == DriveState::Mounting;
                if wanted {
                    known.drive = match &result {
                        Ok(mounts) => {
                            known.mounts = mounts.clone();
                            DriveState::Mounted
                        }
                        Err(error) => DriveState::Failed(error.clone()),
                    };
                }
                wanted
            };
            match result {
                Ok(mounts) if !wanted => release(&mounts).await,
                Ok(_) => {
                    app.load_wallpaper(&device);
                    if app.state.lock().device(&device).photos.is_empty() {
                        app.scan_photos(&device);
                    }
                }
                Err(error) => crate::log!("[Drive] {error}"),
            }
            app.touch();
        });
    }

    async fn mount_volumes(self: &Arc<Self>, device: &str) -> Result<Vec<PathBuf>, String> {
        if !crate::util::in_path("sshfs") {
            return Err("Phone drives need sshfs. Install it with: sudo apt install sshfs".into());
        }
        let name = self.state.lock().link(device).map(|l| l.name().to_string()).ok_or("The phone isn’t connected.")?;
        let login = self.login(device).await?;
        let hosts = crate::paths::data().join("known-hosts");
        crate::paths::private_dir(&hosts).map_err(|e| e.to_string())?;
        let name = crate::util::safe_filename(&name.replace('/', "-"), "Phone");
        let mut mounts = Vec::new();
        for (index, (path, volume)) in login.volumes.iter().enumerate() {
            let folder = if index == 0 { name.clone() } else { crate::util::safe_filename(&format!("{name} ({})", volume.replace('/', "-")), "Storage") };
            let mounted = free_mount_point(&crate::paths::mounts(), &folder);
            let mounted = match mounted {
                Ok(point) => self.mount_one(device, &login, path, &point, &hosts.join(device)).await.map(|()| point),
                Err(error) => Err(error.to_string()),
            };
            match mounted {
                Ok(point) => mounts.push(point),
                // An SD card that won't mount shouldn't take the main storage with it.
                Err(error) if index > 0 => crate::log!("[Drive] {volume}: {error}"),
                Err(error) => return Err(error),
            }
        }
        Ok(mounts)
    }

    async fn mount_one(self: &Arc<Self>, device: &str, login: &Login, path: &str, point: &Path, known_hosts: &Path) -> Result<(), String> {
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let options = [
            "password_stdin".to_string(),
            "PreferredAuthentications=password".into(),
            "PubkeyAuthentication=no".into(),
            // Remembers the phone's server the first time and refuses another later.
            "StrictHostKeyChecking=accept-new".into(),
            format!("UserKnownHostsFile={}", known_hosts.display()),
            format!("HostKeyAlias=nearo-{device}"),
            "HostKeyAlgorithms=+ssh-rsa".into(),
            "ConnectTimeout=10".into(),
            "ServerAliveInterval=5".into(),
            "ServerAliveCountMax=3".into(),
            format!("uid={uid},gid={gid}"),
            format!("fsname=nearo-{device}"),
        ];
        let mut child = tokio::process::Command::new("sshfs")
            .arg(format!("{}@{}:{path}", login.user, login.host))
            .arg(point)
            .args(["-f", "-F", "/dev/null", "-p", &login.port.to_string()])
            .args(options.iter().flat_map(|o| ["-o", o]))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("Couldn’t start sshfs: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(format!("{}\n", login.password).as_bytes()).await;
        }
        for _ in 0..150 {
            if is_mounted(point) {
                self.watch_mount(device, point.to_path_buf(), child);
                return Ok(());
            }
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = child.kill().await;
        let mut message = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = tokio::time::timeout(Duration::from_secs(1), stderr.read_to_string(&mut message)).await;
        }
        let _ = std::fs::remove_dir(point);
        crate::log!("[Drive] sshfs: {}", message.trim());
        let last = message.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no answer from the phone");
        Err(if message.contains("HOST IDENTIFICATION HAS CHANGED") {
            "The phone’s file server has a different key than before. Unpair and pair again if you reinstalled KDE Connect.".into()
        } else {
            format!("Couldn’t open the phone’s storage: {last}")
        })
    }

    /// Notices when the drive is unmounted from the file manager.
    fn watch_mount(self: &Arc<Self>, device: &str, point: PathBuf, mut child: tokio::process::Child) {
        let (app, device) = (self.clone(), device.to_string());
        tokio::spawn(async move {
            let _ = child.wait().await;
            release(std::slice::from_ref(&point)).await;
            let mut state = app.state.lock();
            let known = state.device(&device);
            if known.mounts.contains(&point) {
                known.mounts.retain(|m| *m != point);
                if known.mounts.is_empty() {
                    known.drive = DriveState::Ejected;
                }
                drop(state);
                app.touch();
            }
        });
    }
}

/// An empty folder to mount on. Never one that already holds something.
fn free_mount_point(parent: &Path, name: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(parent)?;
    for number in 1..100 {
        let point = parent.join(if number == 1 { name.to_string() } else { format!("{name} {number}") });
        match std::fs::create_dir(&point) {
            Ok(()) => return Ok(point),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if !is_mounted(&point) && std::fs::read_dir(&point).is_ok_and(|mut d| d.next().is_none()) {
                    return Ok(point);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other("no free folder to mount the phone on"))
}

/// Mount points under `folder`, and what is mounted there.
fn mounted() -> Vec<(PathBuf, String)> {
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    table
        .lines()
        .filter_map(|line| {
            let (mount, source) = line.split_once(" - ")?;
            Some((unescape(mount.split(' ').nth(4)?), source.split(' ').nth(1)?.to_string()))
        })
        .collect()
}

/// The kernel writes spaces and such in octal.
fn unescape(field: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let bytes = field.as_bytes();
    let (mut out, mut index) = (Vec::new(), 0);
    while index < bytes.len() {
        let octal = (bytes[index] == b'\\').then(|| field.get(index + 1..index + 4)).flatten();
        match octal.and_then(|o| u8::from_str_radix(o, 8).ok()) {
            Some(byte) => {
                out.push(byte);
                index += 4;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    std::ffi::OsString::from_vec(out).into()
}

fn is_mounted(point: &Path) -> bool {
    mounted().iter().any(|(path, _)| path == point)
}

/// Unmounts and removes the empty folders left behind.
pub async fn release(points: &[PathBuf]) {
    for point in points {
        if is_mounted(point) {
            let path = point.to_string_lossy();
            if crate::util::output("fusermount3", &["-u", &path], 5).await.is_none() {
                // Still in use somewhere: detach it now, finish when that closes.
                crate::util::output("fusermount3", &["-uz", &path], 5).await;
            }
        }
        // Only ever removes an empty folder.
        let _ = std::fs::remove_dir(point);
    }
    let _ = std::fs::remove_dir(crate::paths::mounts());
}

/// Clears drives left by a run that didn't end normally.
pub async fn clean_up() {
    let folder = crate::paths::mounts();
    let leftover: Vec<PathBuf> =
        mounted().into_iter().filter(|(path, source)| path.starts_with(&folder) && source.starts_with("nearo-")).map(|(path, _)| path).collect();
    release(&leftover).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_points_with_spaces() {
        assert_eq!(unescape("/home/a/Nearo/Pixel\\04010"), PathBuf::from("/home/a/Nearo/Pixel 10"));
    }

    #[test]
    fn a_folder_with_files_is_never_mounted_over() {
        let parent = std::env::temp_dir().join(format!("nearo-test-{}", crate::util::token(6)));
        std::fs::create_dir_all(parent.join("Pixel")).unwrap();
        std::fs::write(parent.join("Pixel/keep.txt"), "x").unwrap();
        assert_eq!(free_mount_point(&parent, "Pixel").unwrap(), parent.join("Pixel 2"));
        std::fs::remove_dir_all(parent).unwrap();
    }
}
