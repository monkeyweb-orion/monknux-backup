//! `run`: database dumps, files, and retention.

use crate::config::{CONFIG_DIR, CREDENTIALS_FILE, Config, Dump, PASSWORD_FILE};
use crate::restic::{self, CACHE_DIR, FILES_TAG, Failure, Restic, dump_tag};
use crate::state::{Outcome, Run, STATE_DIR, State};
use crate::system::{self, human_bytes, now_unix};
use anyhow::Result;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// A random value is saved in this file and in a tag of the snapshot, and `verify` compares both
pub const CANARY_FILE: &str = "/var/lib/monknux/backup/canary";
pub const CANARY_TAG: &str = "monknux-canary-";
const PRUNE_INTERVAL: u64 = 6 * 86_400 + 43_200;

/// Services that `setup` detects, and how to dump them
pub const DATABASES: [Database; 2] = [
    Database {
        name: "postgresql",
        service: "postgresql.service",
        user: "postgres",
        command: &["pg_dumpall"],
        end_marker: "PostgreSQL database cluster dump complete",
    },
    Database {
        name: "mariadb",
        service: "mariadb.service",
        user: "root",
        command: &[
            "mariadb-dump",
            "--all-databases",
            "--single-transaction",
            "--routines",
            "--events",
        ],
        end_marker: "-- Dump completed",
    },
];

pub struct Database {
    pub name: &'static str,
    service: &'static str,
    user: &'static str,
    command: &'static [&'static str],
    end_marker: &'static str,
}

impl Database {
    pub fn is_active(&self) -> bool {
        system::succeeds("systemctl", &["is-active", "--quiet", self.service])
    }

    pub fn dump(&self) -> Dump {
        Dump {
            name: self.name.into(),
            user: self.user.into(),
            command: self.command.iter().map(ToString::to_string).collect(),
            end_marker: Some(self.end_marker.into()),
        }
    }
}

/// Everything that went wrong in a run
#[derive(Default)]
struct Report {
    failed: bool,
    incomplete: bool,
    uploaded: u64,
    messages: Vec<String>,
}

impl Report {
    fn note(&mut self, text: String) {
        eprintln!("Warning: {text}");
        self.messages.push(text);
    }

    fn incomplete(&mut self, text: String) {
        self.incomplete = true;
        self.note(text);
    }

    fn fail(&mut self, text: String) {
        self.failed = true;
        self.note(text);
    }

    fn outcome(&self) -> Outcome {
        match (self.failed, self.incomplete) {
            (true, _) => Outcome::Failed,
            (_, true) => Outcome::Partial,
            _ => Outcome::Success,
        }
    }
}

pub fn run(dry_run: bool, wait: bool) -> Result<Outcome> {
    let config = Config::load()?;
    let _lock = system::lock(wait)?;
    system::make_dir(Path::new(CACHE_DIR), 0o700)?;
    if dry_run {
        return preview(&config);
    }

    let mut state = State::load();
    let started = now_unix();
    let mut last = Run {
        started_unix: started,
        finished_unix: None,
        result: Outcome::Started,
        uploaded_bytes: 0,
        messages: vec![],
    };
    // If the server stops in the middle, the state shows it
    state.last_run = Some(last.clone());
    state.save()?;

    let restic = Restic::new(&config);
    let mut report = Report::default();
    for dump in &config.dumps {
        if let Err(e) = back_up_dump(&restic, &config, dump, &mut report) {
            report.fail(format!("dump {}: {e}", dump.name));
        }
    }
    if let Err(e) = back_up_files(&restic, &config, &mut report) {
        report.fail(format!("files: {e}"));
    }
    for database in DATABASES.iter().filter(|d| d.is_active()) {
        let program = database.command[0];
        if !config
            .dumps
            .iter()
            .any(|d| d.name == database.name || d.command.iter().any(|a| a.contains(program)))
        {
            report.note(format!("{} is running but has no dump", database.name));
        }
    }

    // Old backups are only deleted while new ones work
    let now = now_unix();
    let last_prune = *state.last_prune_unix.get_or_insert(now);
    if !report.failed && now.saturating_sub(last_prune) >= PRUNE_INTERVAL {
        match apply_retention(&restic, &config) {
            Ok(()) => state.last_prune_unix = Some(now),
            Err(e) => report.incomplete(format!("old backups were not deleted: {e}")),
        }
    }

    last.finished_unix = Some(now_unix());
    last.result = report.outcome();
    last.uploaded_bytes = report.uploaded;
    last.messages = report.messages;
    if last.result == Outcome::Success {
        state.last_success_unix = last.finished_unix;
    }
    println!(
        "{} in {} s, {} uploaded.",
        match last.result {
            Outcome::Success => "Backup complete",
            Outcome::Partial => "Backup incomplete",
            _ => "Backup FAILED",
        },
        now_unix().saturating_sub(started),
        human_bytes(last.uploaded_bytes)
    );
    let outcome = last.result;
    state.last_run = Some(last);
    state.save()?;
    Ok(outcome)
}

fn back_up_dump(restic: &Restic, config: &Config, dump: &Dump, report: &mut Report) -> Result<()> {
    println!("Backing up the {} dump.", dump.name);
    let (summary, result) = restic.backup(&dump_args(&config.repository.host, dump))?;
    result?;
    let summary = summary.ok_or(Failure::Other)?;
    report.uploaded += summary.data_added_packed;
    if summary.total_bytes_processed == 0 {
        anyhow::bail!("the command printed nothing");
    }
    Ok(())
}

fn dump_args(host: &str, dump: &Dump) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        format!("--host={host}").into(),
        format!("--tag={}", dump_tag(&dump.name)).into(),
        format!("--stdin-filename={}.sql", dump.name).into(),
        "--stdin-from-command".into(),
        "--".into(),
        "runuser".into(),
        "-u".into(),
        dump.user.clone().into(),
        "--".into(),
    ];
    args.extend(dump.command.iter().map(OsString::from));
    args
}

fn back_up_files(restic: &Restic, config: &Config, report: &mut Report) -> Result<()> {
    println!("Backing up files.");
    let (paths, missing) = existing_paths(&config.files.paths);
    for path in missing {
        // Restic 0.18 ignores a missing folder without an error
        report.incomplete(format!("{} does not exist", path.display()));
    }
    save_package_lists(report);
    let canary = system::random_hex(16)?;
    system::write_file(Path::new(CANARY_FILE), canary.as_bytes(), 0o600)?;

    let mut args = file_args(config, &paths);
    args.insert(0, format!("--tag={CANARY_TAG}{canary}").into());
    let (summary, result) = restic.backup(&args)?;
    match result {
        Err(Failure::Incomplete) if summary.is_some() => {
            report.incomplete(format!("files: {}", Failure::Incomplete));
        }
        other => other?,
    }
    report.uploaded += summary.ok_or(Failure::Other)?.data_added_packed;
    Ok(())
}

fn existing_paths(paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    paths.iter().cloned().partition(|p| p.exists())
}

fn file_args(config: &Config, paths: &[PathBuf]) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        format!("--host={}", config.repository.host).into(),
        format!("--tag={FILES_TAG}").into(),
        "--exclude-caches".into(),
        // The recovery kit has the password, and the access key can be created again
        format!("--exclude={CONFIG_DIR}/{PASSWORD_FILE}").into(),
        format!("--exclude={CONFIG_DIR}/{CREDENTIALS_FILE}").into(),
        format!("--exclude={CACHE_DIR}").into(),
    ];
    args.extend(
        config
            .files
            .exclude
            .iter()
            .map(|e| format!("--exclude={e}").into()),
    );
    args.push("--".into());
    args.extend(
        restic::with_link_targets(paths)
            .into_iter()
            .map(OsString::from),
    );
    args.push("/var/lib/monknux".into());
    args
}

/// The packages of the server, to install them again on a new one
fn save_package_lists(report: &mut Report) {
    for (file, program, args) in [
        ("packages.txt", "dpkg", ["--get-selections"]),
        ("packages-manual.txt", "apt-mark", ["showmanual"]),
    ] {
        let saved = system::output(program, &args).is_some_and(|out| {
            system::write_file(&Path::new(STATE_DIR).join(file), &out, 0o600).is_ok()
        });
        if !saved {
            report.note(format!("could not save the package list {file}"));
        }
    }
}

/// Each kind of backup is handled apart. Grouping by host only means that changing the list of
/// folders does not leave old snapshots behind.
fn retention_args(config: &Config, tag: &str) -> Vec<String> {
    let keep = &config.retention;
    vec![
        "forget".into(),
        "--quiet".into(),
        "--retry-lock=10m".into(),
        format!("--host={}", config.repository.host),
        format!("--tag={tag}"),
        "--group-by=host".into(),
        format!("--keep-daily={}", keep.daily),
        format!("--keep-weekly={}", keep.weekly),
        format!("--keep-monthly={}", keep.monthly),
    ]
}

fn apply_retention(restic: &Restic, config: &Config) -> Result<()> {
    println!("Deleting old backups.");
    // Only removes locks that an interrupted run left behind
    restic.run(&["unlock", "--quiet"])?;
    let dumps = config.dumps.iter().map(|d| dump_tag(&d.name));
    for tag in dumps.chain([FILES_TAG.to_string()]) {
        restic.run(&retention_args(config, &tag))?;
    }
    restic.run(&["prune", "--quiet", "--retry-lock=10m"])?;
    Ok(())
}

fn preview(config: &Config) -> Result<Outcome> {
    let (paths, missing) = existing_paths(&config.files.paths);
    for dump in &config.dumps {
        println!("Dump: {} ({})", dump.name, dump.command.join(" "));
    }
    for path in &missing {
        println!("Missing: {}", path.display());
    }
    let mut args = file_args(config, &paths);
    args.insert(0, "--dry-run".into());
    let (summary, result) = Restic::new(config).backup(&args)?;
    let outcome = match result {
        Ok(()) if missing.is_empty() => Outcome::Success,
        Ok(()) | Err(Failure::Incomplete) => Outcome::Partial,
        Err(e) => return Err(e.into()),
    };
    let summary = summary.ok_or(Failure::Other)?;
    println!(
        "Files: {} ({}), about {} to upload. Nothing was changed.",
        summary.total_files_processed,
        human_bytes(summary.total_bytes_processed),
        human_bytes(summary.data_added_packed)
    );
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::SAMPLE;

    fn text(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    #[test]
    fn builds_the_arguments_without_a_shell() {
        let config = Config::parse(SAMPLE).unwrap();
        assert_eq!(
            text(&dump_args("srv1", &config.dumps[0])),
            [
                "--host=srv1",
                "--tag=monknux-db-postgresql",
                "--stdin-filename=postgresql.sql",
                "--stdin-from-command",
                "--",
                "runuser",
                "-u",
                "postgres",
                "--",
                "pg_dumpall"
            ]
        );
        let args = file_args(&config, &config.files.paths);
        let args = text(&args);
        assert!(args.contains(&"--exclude=/etc/monknux-backup/password"));
        assert!(args.contains(&"--exclude=/etc/monknux-backup/credentials"));
        assert!(args.contains(&"--exclude=/home/*/.cache"));
        assert_eq!(
            args[args.len() - 4..],
            ["--", "/etc", "/home", "/var/lib/monknux"]
        );
        // Btrfs subvolumes would be left out without an error
        assert!(!args.contains(&"--one-file-system"));
    }

    #[test]
    fn retention_always_names_the_host_and_the_tag() {
        let config = Config::parse(SAMPLE).unwrap();
        let args = retention_args(&config, FILES_TAG);
        for expected in ["--host=srv1", "--tag=monknux-files", "--keep-daily=7"] {
            assert!(args.iter().any(|a| a == expected));
        }
    }

    #[test]
    fn finds_missing_paths_and_the_worst_result() {
        let (found, missing) = existing_paths(&["/etc".into(), "/does/not/exist".into()]);
        assert_eq!((found.len(), missing.len()), (1, 1));
        let mut report = Report::default();
        assert_eq!(report.outcome(), Outcome::Success);
        report.incomplete("x".into());
        assert_eq!(report.outcome(), Outcome::Partial);
        report.fail("y".into());
        assert_eq!(report.outcome(), Outcome::Failed);
    }
}
