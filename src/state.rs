//! `/var/lib/monknux/backup/state.json`: results only, readable by every user. No secrets, and no
//! names of files that restic reported.

use crate::system::{self, ago};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

pub const STATE_DIR: &str = "/var/lib/monknux/backup";
const STATE_FILE: &str = "/var/lib/monknux/backup/state.json";
const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Still running, or interrupted
    Started,
    Success,
    /// There is a backup, but something is missing from it
    Partial,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub started_unix: u64,
    pub finished_unix: Option<u64>,
    pub result: Outcome,
    pub uploaded_bytes: u64,
    pub messages: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Verification {
    pub finished_unix: u64,
    pub ok: bool,
    pub messages: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub schema_version: u32,
    pub configured_unix: Option<u64>,
    pub last_success_unix: Option<u64>,
    pub last_prune_unix: Option<u64>,
    pub last_run: Option<Run>,
    pub last_verify: Option<Verification>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Health {
    Ok,
    Warning,
    Failure,
}

impl State {
    /// A missing or damaged file must not stop the backups, so it counts as empty
    pub fn load() -> Self {
        match fs::read(STATE_FILE) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                eprintln!("Warning: ignoring the damaged {STATE_FILE}: {e}");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&mut self) -> Result<()> {
        self.schema_version = 1;
        system::make_dir(Path::new(STATE_DIR), 0o755)?;
        let text = serde_json::to_string_pretty(self)? + "\n";
        system::write_file(Path::new(STATE_FILE), text.as_bytes(), 0o644)
    }

    /// What needs attention, without network access
    pub fn health(&self, now: u64) -> (Health, Vec<String>) {
        let mut health = Health::Ok;
        let mut notes = Vec::new();
        let mut note = |level: Health, text: String| {
            health = health.max(level);
            notes.push(text);
        };

        let since = self.last_success_unix.or(self.configured_unix);
        let age = now.saturating_sub(since.unwrap_or(now));
        if age > 2 * DAY {
            let level = if age > 7 * DAY {
                Health::Failure
            } else {
                Health::Warning
            };
            let last = self
                .last_success_unix
                .map_or("never".to_string(), |t| ago(t, now));
            note(level, format!("last complete backup: {last}"));
        }
        match self.last_run.as_ref().map(|r| (r.result, r.started_unix)) {
            Some((Outcome::Failed, _)) => note(Health::Failure, "the last backup failed".into()),
            Some((Outcome::Partial, _)) => {
                note(Health::Warning, "the last backup is incomplete".into());
            }
            Some((Outcome::Started, t)) if now.saturating_sub(t) > DAY => {
                note(Health::Warning, "the last backup was interrupted".into());
            }
            _ => {}
        }
        match &self.last_verify {
            Some(v) if !v.ok => note(Health::Failure, "the last restore test failed".into()),
            verify => {
                let since = verify.as_ref().map(|v| v.finished_unix);
                let since = since.or(self.configured_unix).unwrap_or(now);
                if now.saturating_sub(since) > 45 * DAY {
                    note(
                        Health::Warning,
                        "no restore test in the last 45 days".into(),
                    );
                }
            }
        }
        (health, notes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(result: Outcome) -> State {
        State {
            configured_unix: Some(0),
            last_success_unix: Some(100 * DAY),
            last_run: Some(Run {
                started_unix: 100 * DAY,
                finished_unix: None,
                result,
                uploaded_bytes: 0,
                messages: vec![],
            }),
            last_verify: Some(Verification {
                finished_unix: 100 * DAY,
                ok: true,
                messages: vec![],
            }),
            ..State::default()
        }
    }

    #[test]
    fn reports_old_failed_and_missing_backups() {
        let level = |s: &State, day: u64| s.health(day * DAY + HOUR).0;
        let good = state(Outcome::Success);
        assert_eq!(level(&good, 101), Health::Ok);
        assert_eq!(level(&good, 102), Health::Warning);
        assert_eq!(level(&good, 107), Health::Failure);
        assert_eq!(level(&state(Outcome::Partial), 100), Health::Warning);
        assert_eq!(level(&state(Outcome::Failed), 100), Health::Failure);
        assert_eq!(level(&state(Outcome::Started), 100), Health::Ok);
        assert_eq!(level(&state(Outcome::Started), 101), Health::Warning);

        let mut unverified = state(Outcome::Success);
        unverified.last_success_unix = Some(145 * DAY);
        assert_eq!(level(&unverified, 145), Health::Warning);
        unverified.last_verify.as_mut().unwrap().ok = false;
        assert_eq!(level(&unverified, 145), Health::Failure);

        let new = State {
            configured_unix: Some(0),
            ..State::default()
        };
        assert_eq!(level(&new, 1), Health::Ok);
        assert_eq!(level(&new, 3), Health::Warning);
    }
}
