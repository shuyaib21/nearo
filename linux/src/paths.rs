//! Where Nearo keeps its files, following the XDG base directory specification.

use std::path::{Path, PathBuf};

fn base(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Settings: `~/.config/nearo`.
pub fn config() -> PathBuf {
    base("XDG_CONFIG_HOME", ".config").join("nearo")
}

/// Identity, pairings, contacts and call history: `~/.local/share/nearo`.
pub fn data() -> PathBuf {
    base("XDG_DATA_HOME", ".local/share").join("nearo")
}

/// Anything that can be rebuilt: `~/.cache/nearo`.
pub fn cache() -> PathBuf {
    base("XDG_CACHE_HOME", ".cache").join("nearo")
}

pub fn autostart() -> PathBuf {
    base("XDG_CONFIG_HOME", ".config").join("autostart/nearo.desktop")
}

/// The control socket of the running instance.
pub fn socket() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("nearo.sock"),
        _ => data().join("nearo.sock"),
    }
}

/// `~/Downloads`, or wherever the desktop has moved it.
pub fn downloads() -> PathBuf {
    let config = base("XDG_CONFIG_HOME", ".config").join("user-dirs.dirs");
    std::fs::read_to_string(config)
        .ok()
        .and_then(|text| {
            let value = text.lines().find_map(|l| l.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?;
            let value = value.trim().trim_matches('"');
            Some(match value.strip_prefix("$HOME") {
                Some(rest) => home().join(rest.trim_start_matches('/')),
                None => PathBuf::from(value),
            })
        })
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join("Downloads"))
}

/// Phones are mounted here, so they show up in the file manager's sidebar.
pub fn mounts() -> PathBuf {
    home().join("Nearo")
}

/// Creates a folder only this user can read.
pub fn private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !path.is_dir() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

/// Replaces a file in one step, readable only by this user.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", crate::util::token(4)));
    let temporary = path.with_file_name(name);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|_| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}
