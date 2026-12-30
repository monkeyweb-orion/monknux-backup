//! Small helpers around files, time, and system commands.

use anyhow::{Context, Result, bail};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const LOCK_FILE: &str = "/run/monknux-backup.lock";
const TIMERS: [&str; 2] = ["monknux-backup.timer", "monknux-backup-verify.timer"];

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn require_root() -> Result<()> {
    if fs::metadata("/proc/self")?.uid() != 0 {
        bail!("this command must run as root (use sudo)");
    }
    Ok(())
}

pub fn hostname() -> Result<String> {
    let name = fs::read_to_string("/proc/sys/kernel/hostname")?;
    Ok(name.trim().to_string())
}

/// `bytes` random bytes from the kernel, in hexadecimal
pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buffer)?;
    Ok(buffer.iter().map(|b| format!("{b:02x}")).collect())
}

/// Create a folder and set its mode, even if it already exists
pub fn make_dir(path: &Path, mode: u32) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(path)
        .and_then(|()| fs::set_permissions(path, Permissions::from_mode(mode)))
        .with_context(|| format!("failed to create {}", path.display()))
}

/// Replace a file in one step: after a crash, either the old or the new content is there
pub fn write_file(path: &Path, content: &[u8], mode: u32) -> Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = Path::new(&temporary);
    let write = || -> std::io::Result<()> {
        let _ = fs::remove_file(temporary);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(temporary)?;
        file.write_all(content)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(temporary, path)
    };
    write().with_context(|| format!("failed to write {}", path.display()))
}

/// Only one `setup`, `run`, or `verify` at a time. The lock ends with the returned file.
pub fn lock(wait: bool) -> Result<File> {
    // Not readable by other users: any of them could hold the lock and stop the backups
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(LOCK_FILE)
        .with_context(|| format!("failed to open {LOCK_FILE}"))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) if wait => {
            println!("Waiting for another backup or verification to finish.");
            file.lock()?;
        }
        Err(TryLockError::WouldBlock) => bail!("another backup or verification is running"),
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    Ok(file)
}

/// Whether a command runs and succeeds, without showing its output
pub fn succeeds(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The output of a command, or nothing if it fails
pub fn output(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

pub fn set_timers(enabled: bool) -> Result<()> {
    let action = if enabled { "enable" } else { "disable" };
    let status = Command::new("systemctl")
        .args([action, "--now"])
        .args(TIMERS)
        .status()
        .context("failed to run systemctl")?;
    if !status.success() {
        bail!("systemctl could not {action} the timers");
    }
    Ok(())
}

pub fn timers_enabled() -> bool {
    TIMERS
        .iter()
        .all(|t| succeeds("systemctl", &["is-enabled", "--quiet", t]))
}

pub fn human_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if value < 1024.0 {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1} TiB")
}

/// Time since `then`, for people to read
pub fn ago(then: u64, now: u64) -> String {
    let seconds = now.saturating_sub(then);
    let (value, unit) = match seconds {
        0..60 => return "just now".to_string(),
        60..3600 => (seconds / 60, "minute"),
        3600..172_800 => (seconds / 3600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    format!("{value} {unit}{} ago", if value == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_files_with_the_requested_mode() {
        let dir = std::env::temp_dir().join(format!("mnxbk-{}", random_hex(8).unwrap()));
        make_dir(&dir, 0o700).unwrap();
        let path = dir.join("file");
        write_file(&path, b"old", 0o644).unwrap();
        write_file(&path, b"new", 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn formats_for_people() {
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(ago(100, 130), "just now");
        assert_eq!(ago(0, 3600), "1 hour ago");
        assert_eq!(ago(0, 86_400 * 3), "3 days ago");
        // The clock may have gone back
        assert_eq!(ago(200, 100), "just now");
    }
}
