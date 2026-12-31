//! Small helpers shared by the rest of the app.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn now_ms() -> i64 {
    (now() * 1000.0) as i64
}

/// `bytes` random bytes as hex.
pub fn token(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    openssl::rand::rand_bytes(&mut buffer).expect("the system random generator is unavailable");
    hex(&buffer)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&openssl::sha::sha256(bytes))
}

/// File sizes as file managers write them: decimal units, one decimal place.
pub fn file_size(bytes: i64) -> String {
    let bytes = bytes.max(0) as f64;
    if bytes < 1000.0 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes / 1000.0;
    for unit in ["KB", "MB", "GB"] {
        if value < 1000.0 {
            return if unit == "KB" { format!("{value:.0} KB") } else { format!("{value:.1} {unit}") };
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}

/// "5 minutes ago", for the device list.
pub fn ago(date: f64) -> String {
    let seconds = (now() - date).max(0.0) as i64;
    let (count, unit) = match seconds {
        0..=59 => return "just now".into(),
        60..=3599 => (seconds / 60, "minute"),
        3600..=86_399 => (seconds / 3600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    if unit == "day" && count == 1 {
        return "yesterday".into();
    }
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

/// A name that is safe to create inside a folder, whatever the phone sent.
pub fn safe_filename(name: &str, fallback: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim().trim_start_matches('.').trim();
    if clean.is_empty() {
        return fallback.into();
    }
    // Most filesystems allow 255 bytes; keep the extension when shortening.
    if clean.len() <= 240 {
        return clean.into();
    }
    let (stem, extension) = match clean.rsplit_once('.') {
        Some((stem, ext)) if ext.len() <= 16 => (stem, format!(".{ext}")),
        _ => (clean, String::new()),
    };
    let mut end = 240 - extension.len();
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{extension}", &stem[..end])
}

/// Claims `name` in `folder`, or "name 2", "name 3"… so nothing is overwritten.
/// The empty file is created here, so two transfers can't pick the same name.
pub fn claim_unique(folder: &Path, name: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(folder)?;
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    for number in 1..10_000 {
        let candidate = if number == 1 { name.to_string() } else { format!("{stem} {number}{extension}") };
        let path = folder.join(candidate);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other("too many files share this name"))
}

/// Moves a file, copying when the destination is on another filesystem.
pub fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)?;
    let _ = std::fs::remove_file(from);
    Ok(())
}

/// Starts a program that outlives this call, without leaving a zombie behind.
pub fn launch(program: &str, arguments: &[&str]) -> bool {
    let child = std::process::Command::new(program)
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match child {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(error) => {
            crate::log!("[Launch] Could not start {program}: {error}");
            false
        }
    }
}

/// Runs a program and returns its output, or nothing if it fails or takes too long.
pub async fn output(program: &str, arguments: &[&str], seconds: u64) -> Option<String> {
    let run = tokio::process::Command::new(program)
        .args(arguments)
        .env("LC_ALL", "C.UTF-8")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let result = tokio::time::timeout(std::time::Duration::from_secs(seconds), run).await.ok()?.ok()?;
    result.status.success().then(|| String::from_utf8_lossy(&result.stdout).into_owned())
}

pub fn in_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// Timestamped line on standard error, which systemd keeps in the journal.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { eprintln!("{} {}", chrono::Local::now().format("%H:%M:%S%.3f"), format!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_from_the_phone_stay_inside_the_folder() {
        assert_eq!(safe_filename("../../.bashrc", "file"), "bashrc");
        assert_eq!(safe_filename("/etc/passwd", "file"), "passwd");
        assert_eq!(safe_filename("..", "file"), "file");
        assert_eq!(safe_filename("a\u{0}b\n.txt", "file"), "ab.txt");
        assert!(safe_filename(&("ü".repeat(300) + ".jpg"), "file").ends_with(".jpg"));
        assert!(safe_filename(&("ü".repeat(300) + ".jpg"), "file").len() <= 240);
    }

    #[test]
    fn received_files_never_overwrite() {
        let folder = std::env::temp_dir().join(format!("nearo-test-{}", token(6)));
        let first = claim_unique(&folder, "a.tar.gz").unwrap();
        let second = claim_unique(&folder, "a.tar.gz").unwrap();
        assert!(first.ends_with("a.tar.gz"));
        assert!(second.ends_with("a.tar 2.gz"));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn sizes_read_like_a_file_manager() {
        assert_eq!(file_size(12), "12 bytes");
        assert_eq!(file_size(384_000), "384 KB");
        assert_eq!(file_size(1_680_000), "1.7 MB");
    }
}
