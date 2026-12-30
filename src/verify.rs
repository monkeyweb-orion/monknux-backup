//! `verify`: proves that the data comes back.

use crate::config::{Config, Dump, Provider};
use crate::restic::{CACHE_DIR, FILES_TAG, Restic, dump_tag, literal_pattern};
use crate::run::{CANARY_FILE, CANARY_TAG};
use crate::state::{State, Verification};
use crate::system::{self, now_unix};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};

const SAMPLE_FILES: usize = 20;
const SAMPLE_BYTES: u64 = 50 * 1024 * 1024;
const TAIL: usize = 4096;

pub fn verify(wait: bool) -> Result<bool> {
    let config = Config::load()?;
    let _lock = system::lock(wait)?;
    system::make_dir(Path::new(CACHE_DIR), 0o700)?;
    let restic = Restic::new(&config);
    let mut problems = Vec::new();
    let mut step = |name: &str, result: Result<String>| match result {
        Ok(text) => println!("OK: {name}: {text}"),
        Err(e) => {
            eprintln!("FAILED: {name}: {e:#}");
            // `e` alone: the full chain may name files of the server
            problems.push(format!("{name}: {e}"));
        }
    };

    step("repository", check_repository(&restic, &config));
    step("files", check_files(&restic, &config));
    for dump in &config.dumps {
        let name = format!("dump {}", dump.name);
        step(&name, check_dump(&restic, &config, dump));
    }

    let ok = problems.is_empty();
    let mut state = State::load();
    state.last_verify = Some(Verification {
        finished_unix: now_unix(),
        ok,
        messages: problems,
    });
    state.save()?;
    Ok(ok)
}

fn check_repository(restic: &Restic, config: &Config) -> Result<String> {
    // Amazon charges for downloads
    let percent = if config.repository.provider == Provider::S3 {
        1
    } else {
        5
    };
    restic.run(&[
        "check",
        "--quiet",
        "--retry-lock=10m",
        &format!("--read-data-subset={percent}%"),
    ])?;
    Ok(format!("structure and {percent}% of the data checked"))
}

#[derive(Deserialize)]
struct Snapshot {
    id: String,
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct Node {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    size: u64,
}

/// Removes the restored files, also after an error
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let dir = Path::new(CACHE_DIR).join("verify");
        // Left behind if the server stopped during a verification
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        system::make_dir(&dir, 0o700)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Restore the canary and a random sample of the latest snapshot
fn check_files(restic: &Restic, config: &Config) -> Result<String> {
    let mut seed = u64::from_str_radix(&system::random_hex(8)?, 16)?;
    let host = format!("--host={}", config.repository.host);
    let tag = format!("--tag={FILES_TAG}");
    let (listing, result) = restic.stream(&["ls", "--json", &host, &tag, "latest"], |out| {
        read_listing(out, &mut seed)
    })?;
    result?;
    let (snapshot, sample) = listing.context("there is no backup of the files yet")?;

    let expected = snapshot
        .tags
        .iter()
        .find_map(|t| t.strip_prefix(CANARY_TAG));
    let canary = restic.run(&["dump", &snapshot.id, CANARY_FILE])?;
    if expected.is_none_or(|e| e.as_bytes() != canary) {
        bail!("the test file came back with different content");
    }

    if !sample.is_empty() {
        let scratch = Scratch::new()?;
        let mut args = vec![
            "restore".to_string(),
            snapshot.id,
            "--quiet".into(),
            "--verify".into(),
            format!("--target={}", scratch.0.display()),
        ];
        args.extend(
            sample
                .iter()
                .map(|n| format!("--include={}", literal_pattern(&n.path))),
        );
        restic.run(&args)?;
        for node in &sample {
            let restored = scratch.0.join(node.path.trim_start_matches('/'));
            let size = fs::symlink_metadata(&restored).map(|m| m.len());
            if !size.is_ok_and(|s| s == node.size) {
                bail!("a restored file is missing or has the wrong size");
            }
        }
    }
    Ok(format!(
        "test file and {} random files restored",
        sample.len()
    ))
}

/// The first line of `restic ls --json` is the snapshot, and each of the others is a file.
/// The sample is chosen while reading, so the list is never kept in memory.
fn read_listing(out: &mut dyn BufRead, seed: &mut u64) -> Result<Option<(Snapshot, Vec<Node>)>> {
    let mut lines = out.split(b'\n');
    let Some(first) = lines.next() else {
        return Ok(None);
    };
    let snapshot = serde_json::from_slice(&first?).context("unexpected output from restic ls")?;
    let mut sample: Vec<Node> = Vec::new();
    let mut seen = 0;
    for line in lines {
        let Ok(node) = serde_json::from_slice::<Node>(&line?) else {
            continue;
        };
        if node.kind != "file"
            || node.size > SAMPLE_BYTES / SAMPLE_FILES as u64
            || node.path.contains(char::REPLACEMENT_CHARACTER)
        {
            continue;
        }
        seen += 1;
        if sample.len() < SAMPLE_FILES {
            sample.push(node);
        } else {
            let slot = (next_random(seed) % seen) as usize;
            if slot < SAMPLE_FILES {
                sample[slot] = node;
            }
        }
    }
    Ok(Some((snapshot, sample)))
}

/// SplitMix64: good enough to choose files
fn next_random(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Read the whole latest dump, without writing it to the disk
fn check_dump(restic: &Restic, config: &Config, dump: &Dump) -> Result<String> {
    let args = [
        "dump".to_string(),
        format!("--host={}", config.repository.host),
        format!("--tag={}", dump_tag(&dump.name)),
        "latest".into(),
        format!("/{}.sql", dump.name),
    ];
    let ((size, tail), result) = restic.stream(&args, |out| size_and_tail(out))?;
    result?;
    if size == 0 {
        bail!("the dump is empty");
    }
    if let Some(marker) = &dump.end_marker
        && !String::from_utf8_lossy(&tail).contains(marker.as_str())
    {
        bail!("the dump does not have the text that marks its end");
    }
    Ok(format!("{} read", system::human_bytes(size)))
}

fn size_and_tail(out: &mut dyn BufRead) -> Result<(u64, Vec<u8>)> {
    let mut size = 0;
    let mut tail = Vec::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = out.read(&mut buffer)?;
        if read == 0 {
            return Ok((size, tail));
        }
        size += read as u64;
        tail.extend_from_slice(&buffer[..read]);
        tail.drain(..tail.len().saturating_sub(TAIL));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_files_from_the_listing() {
        let mut text = String::from(r#"{"id":"abc","tags":["monknux-files","monknux-canary-1"]}"#);
        text += "\n{\"path\":\"/d\",\"type\":\"dir\"}\n";
        for i in 0..500 {
            text += &format!("{{\"path\":\"/d/{i}\",\"type\":\"file\",\"size\":{i}}}\n");
        }
        text += "{\"path\":\"/d/big\",\"type\":\"file\",\"size\":99999999999}\n";
        let (snapshot, sample) = read_listing(&mut text.as_bytes(), &mut 7).unwrap().unwrap();
        assert_eq!(snapshot.id, "abc");
        assert_eq!(sample.len(), SAMPLE_FILES);
        assert!(
            sample
                .iter()
                .all(|n| n.kind == "file" && n.path != "/d/big")
        );
        // Not just the first ones
        assert!(sample.iter().any(|n| n.size > 100));
        assert!(read_listing(&mut &b""[..], &mut 7).unwrap().is_none());
    }

    #[test]
    fn keeps_the_end_of_a_dump() {
        let mut data = vec![b'x'; 200_000];
        data.extend_from_slice(b"-- Dump completed\n");
        let (size, tail) = size_and_tail(&mut &data[..]).unwrap();
        assert_eq!(size, data.len() as u64);
        assert_eq!(tail.len(), TAIL);
        assert!(tail.ends_with(b"-- Dump completed\n"));
    }
}
