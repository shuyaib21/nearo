//! The phone's photo library, indexed from its mounted storage.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use crate::device::Photo;
use crate::service::App;

const FOLDERS: &[&str] = &["DCIM/Camera", "DCIM", "Pictures", "Download"];
/// Reading from the phone is slow; more at once only makes each slower.
static READERS: LazyLock<tokio::sync::Semaphore> = LazyLock::new(|| tokio::sync::Semaphore::new(4));

fn index_file(device: &str) -> PathBuf {
    crate::paths::cache().join("photos").join(format!("{device}.json"))
}

fn walk(root: &Path, folder: &Path, depth: usize, seen: &mut HashSet<PathBuf>, found: &mut Vec<Photo>) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Links aren't followed, so the scan can't leave the phone.
        let Ok(kind) = entry.file_type() else { continue };
        if name.starts_with('.') || kind.is_symlink() {
            continue;
        }
        let path = entry.path();
        if kind.is_dir() {
            if depth < 8 {
                walk(root, &path, depth + 1, seen, found);
            }
            continue;
        }
        if !crate::images::is_photo(&name) || !seen.insert(path.clone()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let parent = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let camera = matches!(parent.to_lowercase().as_str(), "camera" | "dcim");
        found.push(Photo {
            id: path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned(),
            name,
            size: meta.len() as i64,
            modified: meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64()),
            folder: if camera { "Camera".into() } else { parent },
            path,
        });
    }
}

impl App {
    /// The list from last time, so the library opens without the phone.
    pub fn load_photos(&self, device: &str) {
        if std::mem::replace(&mut self.state.lock().device(device).photos_loaded, true) {
            return;
        }
        let saved = std::fs::read(index_file(device)).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let wallpaper = std::fs::read(crate::paths::cache().join("wallpapers").join(format!("{device}.jpg"))).ok();
        let mut state = self.state.lock();
        let known = state.device(device);
        known.photos = saved.unwrap_or_default();
        known.wallpaper = wallpaper.map(|bytes| (crate::util::token(4), bytes));
    }

    pub fn scan_photos(self: &Arc<Self>, device: &str) {
        let root = {
            let mut state = self.state.lock();
            let known = state.device(device);
            let Some(root) = known.mounts.first().cloned() else { return };
            if std::mem::replace(&mut known.loading_photos, true) {
                return;
            }
            root
        };
        self.touch();
        let (app, device) = (self.clone(), device.to_string());
        tokio::spawn(async move {
            let scan = tokio::task::spawn_blocking(move || {
                let (mut seen, mut found) = (HashSet::new(), Vec::new());
                for folder in FOLDERS {
                    walk(&root, &root.join(folder), 0, &mut seen, &mut found);
                }
                found.sort_by(|a, b| b.modified.total_cmp(&a.modified));
                // A drive that vanished mid-scan would look like an empty phone.
                (root.join("DCIM").exists() || !found.is_empty(), found)
            });
            let (complete, photos) = scan.await.unwrap_or_default();
            if complete {
                crate::log!("[Photos] Found {}", photos.len());
                let _ = crate::paths::write_private(&index_file(&device), &serde_json::to_vec(&photos).unwrap_or_default());
            }
            let mut state = app.state.lock();
            let known = state.device(&device);
            known.loading_photos = false;
            if complete {
                known.photos = photos;
            }
            drop(state);
            app.touch();
        });
    }

    pub fn photo(&self, device: &str, id: &str) -> Option<Photo> {
        let mut state = self.state.lock();
        let known = state.device(device);
        let mut photo = known.photos.iter().find(|p| p.id == id)?.clone();
        // The drive may be mounted elsewhere than when the photo was indexed.
        if let Some(root) = known.mounts.first() {
            photo.path = root.join(&photo.id);
        }
        Some(photo)
    }

    pub async fn thumbnail(&self, device: &str, photo: &Photo) -> Option<Vec<u8>> {
        let key = crate::util::sha256_hex(format!("{}|{}", photo.id, photo.modified).as_bytes());
        let cached = crate::paths::cache().join("thumbnails").join(device).join(format!("{}.jpg", &key[..32]));
        if let Ok(bytes) = tokio::fs::read(&cached).await {
            return Some(bytes);
        }
        let _slot = READERS.acquire().await.ok()?;
        let path = photo.path.clone();
        let bytes = tokio::task::spawn_blocking(move || crate::images::shrink(&path, 320, 82)).await.ok()??;
        let _ = crate::paths::write_private(&cached, &bytes);
        Some(bytes)
    }

    pub async fn preview(&self, photo: &Photo) -> Option<Vec<u8>> {
        let _slot = READERS.acquire().await.ok()?;
        let path = photo.path.clone();
        tokio::task::spawn_blocking(move || crate::images::shrink(&path, 1920, 88)).await.ok()?
    }

    /// Copies the original to this device's receive folder.
    pub async fn save_photo(&self, device: &str, photo: &Photo) -> Result<PathBuf, String> {
        let folder = self.receive_folder(device);
        let photo = photo.clone();
        let copy = move || {
            if !photo.path.is_file() {
                return Err("Connect the phone drive to save this photo.".to_string());
            }
            let name = crate::util::safe_filename(&photo.name, "Photo");
            let destination = crate::util::claim_unique(&folder, &name).map_err(|e| e.to_string())?;
            if let Err(error) = std::fs::copy(&photo.path, &destination) {
                let _ = std::fs::remove_file(&destination);
                return Err(format!("Couldn’t copy the photo: {error}"));
            }
            Ok(destination)
        };
        tokio::task::spawn_blocking(copy).await.map_err(|e| e.to_string())?
    }

    /// Android keeps the wallpaper private; a copy saved on the phone as
    /// Pictures/Nearo/wallpaper.jpg or .png shows in the overview instead.
    pub fn load_wallpaper(self: &Arc<Self>, device: &str) {
        let Some(root) = self.state.lock().device(device).mounts.first().cloned() else { return };
        let (app, device) = (self.clone(), device.to_string());
        tokio::task::spawn_blocking(move || {
            let candidates = ["jpg", "png"].map(|extension| root.join("Pictures/Nearo/wallpaper").with_extension(extension));
            let usable = |p: &&PathBuf| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && (1..=12 * 1024 * 1024).contains(&m.len()));
            let Some(bytes) = candidates.iter().find(usable).and_then(|p| crate::images::shrink(p, 384, 85)) else { return };
            let _ = crate::paths::write_private(&crate::paths::cache().join("wallpapers").join(format!("{device}.jpg")), &bytes);
            app.state.lock().device(&device).wallpaper = Some((crate::util::token(4), bytes));
            app.touch();
        });
    }
}
