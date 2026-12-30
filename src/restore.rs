//! `list` and `restore`.

use crate::config::Config;
use crate::restic::{self, FILES_TAG, Restic, dump_tag};
use crate::system::{self, human_bytes};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Deserialize)]
struct Snapshot {
    id: String,
    time: String,
    #[serde(default)]
    tags: Vec<String>,
    summary: Option<Size>,
}

#[derive(Deserialize)]
struct Size {
    total_bytes_processed: u64,
}

#[derive(Serialize)]
struct Entry {
    id: String,
    time: String,
    source: String,
    size_bytes: Option<u64>,
}

impl From<Snapshot> for Entry {
    fn from(snapshot: Snapshot) -> Self {
        let source = snapshot
            .tags
            .iter()
            .find_map(|t| match t.as_str() {
                FILES_TAG => Some("files"),
                other => other.strip_prefix("monknux-db-"),
            })
            .unwrap_or("other");
        Self {
            source: source.to_string(),
            id: snapshot.id,
            time: snapshot.time,
            size_bytes: snapshot.summary.map(|s| s.total_bytes_processed),
        }
    }
}

pub fn list(json: bool) -> Result<String> {
    let config = Config::load()?;
    let host = format!("--host={}", config.repository.host);
    let out = Restic::new(&config).run(&["snapshots", "--json", "--no-lock", &host])?;
    let entries: Vec<Entry> = serde_json::from_slice::<Vec<Snapshot>>(&out)?
        .into_iter()
        .map(Entry::from)
        .collect();
    if json {
        let value = serde_json::json!({ "schema_version": 1, "snapshots": entries });
        return Ok(serde_json::to_string_pretty(&value)? + "\n");
    }
    if entries.is_empty() {
        return Ok("There are no backups yet.\n".into());
    }
    let mut text = format!("{:<10}{:<21}{:<16}SIZE\n", "ID", "TIME", "SOURCE");
    for e in &entries {
        let id: String = e.id.chars().take(8).collect();
        // Seconds, without the fraction and the time zone (servers use UTC)
        let time: String = e.time.chars().take(19).collect();
        let size = e.size_bytes.map_or("-".to_string(), human_bytes);
        text += &format!("{id:<10}{time:<21}{:<16}{size}\n", e.source);
    }
    Ok(text)
}

#[derive(Deserialize)]
struct Restored {
    #[serde(default)]
    files_restored: u64,
}

#[derive(Deserialize)]
struct Stats {
    total_size: u64,
}

pub fn restore(snapshot: &str, target: &Path, include: &[String], source: &str) -> Result<()> {
    let config = Config::load()?;
    if snapshot != "latest" && !snapshot.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("invalid snapshot {snapshot:?}: use `latest` or an ID from `list`");
    }
    let tag = if source == "files" {
        FILES_TAG.to_string()
    } else {
        dump_tag(source)
    };
    let created = prepare_target(target)?;
    let result = restore_into(&config, snapshot, target, include, &tag);
    if result.is_err() && created {
        // Only succeeds if nothing was restored
        let _ = fs::remove_dir(target);
    }
    result
}

fn restore_into(
    config: &Config,
    snapshot: &str,
    target: &Path,
    include: &[String],
    tag: &str,
) -> Result<()> {
    let restic = Restic::new(config);
    let host = format!("--host={}", config.repository.host);
    let tag = format!("--tag={tag}");

    if include.is_empty() {
        let args = [
            "stats",
            "--json",
            "--no-lock",
            "--mode=restore-size",
            &host,
            &tag,
            snapshot,
        ];
        let stats: Stats = serde_json::from_slice(&restic.run(&args)?)?;
        let free = restic::free_space(target)?;
        if stats.total_size > free {
            bail!(
                "not enough space in {}: {} needed, {} free",
                target.display(),
                human_bytes(stats.total_size),
                human_bytes(free)
            );
        }
    }

    let mut args = vec![
        "restore".to_string(),
        snapshot.to_string(),
        "--json".into(),
        "--quiet".into(),
        "--no-lock".into(),
        host,
        tag,
    ];
    args.extend(include.iter().map(|i| format!("--include={i}")));
    let mut args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    args.push("--target".into());
    args.push(target.into());
    let out = restic.run(&args)?;
    let restored = out
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Restored>(line).ok())
        .map(|r| r.files_restored)
        .max()
        .unwrap_or(0);
    if restored == 0 {
        // Restic does not treat this as an error
        bail!("nothing was restored: no file matches");
    }
    println!(
        "Restored {restored} files and folders to {}.",
        target.display()
    );
    Ok(())
}

/// Never restore over existing files. Returns whether the folder was created.
fn prepare_target(target: &Path) -> Result<bool> {
    if !target.is_absolute() {
        bail!("--target must be an absolute path");
    }
    match fs::read_dir(target) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                bail!("{} is not empty: use a new folder", target.display());
            }
            Ok(false)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            system::make_dir(target, 0o700)?;
            Ok(true)
        }
        Err(e) => bail!("cannot use {}: {e}", target.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_folders_with_files() {
        assert!(prepare_target(Path::new("/")).is_err());
        assert!(prepare_target(Path::new("/etc")).is_err());
        assert!(prepare_target(Path::new("/etc/passwd")).is_err());
        assert!(prepare_target(Path::new("relative")).is_err());
        let dir = std::env::temp_dir().join(format!("mnxbk-{}", system::random_hex(8).unwrap()));
        assert!(prepare_target(&dir).unwrap());
        assert!(!prepare_target(&dir).unwrap());
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn names_the_source_of_each_snapshot() {
        let json = r#"[{"id":"a","time":"t","tags":["monknux-canary-1","monknux-files"]},
            {"id":"b","time":"t","tags":["monknux-db-mariadb"],"summary":{"total_bytes_processed":5}},
            {"id":"c","time":"t"}]"#;
        let entries: Vec<Entry> = serde_json::from_str::<Vec<Snapshot>>(json)
            .unwrap()
            .into_iter()
            .map(Entry::from)
            .collect();
        let sources: Vec<_> = entries.iter().map(|e| e.source.as_str()).collect();
        assert_eq!(sources, ["files", "mariadb", "other"]);
        assert_eq!(entries[1].size_bytes, Some(5));
    }
}
