//! Runs restic, which does all the work: encryption, upload, and restore.

use crate::config::{CREDENTIALS_FILE, Config, Limits, PASSWORD_FILE, Repository};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub const CACHE_DIR: &str = "/var/cache/monknux-backup";
const ACCESS_TIMEOUT: Duration = Duration::from_secs(25);
pub const FILES_TAG: &str = "monknux-files";

/// The tag of the snapshots of a dump
pub fn dump_tag(name: &str) -> String {
    format!("monknux-db-{name}")
}

/// Why restic stopped. Details go to stderr only, because this text is also saved in a file that
/// every user can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Incomplete,
    NoRepository,
    Locked,
    WrongPassword,
    Timeout,
    Other,
}

impl Failure {
    fn from_code(code: Option<i32>) -> Self {
        match code {
            Some(3) => Self::Incomplete,
            Some(10) => Self::NoRepository,
            Some(11) => Self::Locked,
            Some(12) => Self::WrongPassword,
            // 124 and 137 come from `timeout`. Without a code, a signal ended it.
            Some(124 | 137) => Self::Timeout,
            _ => Self::Other,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Incomplete => "some files could not be read",
            Self::NoRepository => "repository not found: check the bucket and the prefix",
            Self::Locked => "the repository is locked by another process",
            Self::WrongPassword => "wrong repository password",
            Self::Timeout => "stopped after reaching the time limit",
            Self::Other => "restic failed: see the messages above or in the journal",
        })
    }
}

impl std::error::Error for Failure {}

/// The last line of `restic backup --json --quiet`
#[derive(Debug, Deserialize)]
pub struct Summary {
    pub data_added_packed: u64,
    pub total_files_processed: u64,
    pub total_bytes_processed: u64,
}

pub struct Restic {
    env: Vec<(&'static str, OsString)>,
    options: Vec<OsString>,
    deadline: Instant,
}

impl Restic {
    pub fn new(config: &Config) -> Self {
        let dir = Path::new(crate::config::CONFIG_DIR);
        Self::with_secrets(&config.repository, &config.limits, dir)
    }

    /// `secrets` is the folder with the password and the credentials
    pub fn with_secrets(repository: &Repository, limits: &Limits, secrets: &Path) -> Self {
        let env = vec![
            (
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
            ),
            ("HOME", "/root".into()),
            ("LANG", "C.UTF-8".into()),
            // /tmp is kept in memory on Debian 13
            ("TMPDIR", "/var/tmp".into()),
            ("RESTIC_REPOSITORY", repository.url().into()),
            ("RESTIC_PASSWORD_FILE", secrets.join(PASSWORD_FILE).into()),
            ("RESTIC_CACHE_DIR", CACHE_DIR.into()),
            (
                "AWS_SHARED_CREDENTIALS_FILE",
                secrets.join(CREDENTIALS_FILE).into(),
            ),
            ("AWS_DEFAULT_REGION", repository.region.clone().into()),
            // Less memory and a single core, in exchange for time
            ("GOMAXPROCS", "1".into()),
            ("GOGC", "50".into()),
            ("RESTIC_READ_CONCURRENCY", "1".into()),
        ];
        // The default is 5: with 2, the first backup needs a third less memory
        let mut options = vec!["--option=s3.connections=2".into()];
        if limits.upload_kib > 0 {
            options.push(format!("--limit-upload={}", limits.upload_kib).into());
        }
        Self {
            env,
            options,
            deadline: Instant::now() + Duration::from_secs(limits.run_timeout_min * 60),
        }
    }

    /// Restic under `timeout`: version 0.18 can hang when the upload fails during a dump.
    /// The environment is cleared because restic prefers `AWS_*` variables over the file.
    fn command<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Command> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        // For `timeout`, 0 means no limit
        if left.as_secs() == 0 {
            return Err(Failure::Timeout.into());
        }
        let mut command = Command::new("timeout");
        command
            .args(["--foreground", "--signal=INT", "--kill-after=20"])
            .arg(left.as_secs().to_string())
            .arg("restic")
            .args(&self.options)
            .args(args)
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(command)
    }

    /// Run restic and give its output to `read` while it runs. Restic failing is the inner error.
    pub fn stream<S: AsRef<OsStr>, T>(
        &self,
        args: &[S],
        read: impl FnOnce(&mut dyn BufRead) -> Result<T>,
    ) -> Result<(T, Result<(), Failure>)> {
        self.stream_messages(args, read, |text| eprintln!("restic: {text}"))
    }

    fn stream_messages<S: AsRef<OsStr>, T>(
        &self,
        args: &[S],
        read: impl FnOnce(&mut dyn BufRead) -> Result<T>,
        mut show: impl FnMut(String) + Send + 'static,
    ) -> Result<(T, Result<(), Failure>)> {
        let mut child = self
            .command(args)?
            .spawn()
            .context("failed to run restic through `timeout`")?;
        let stderr = child.stderr.take().context("no stderr")?;
        let messages = thread::spawn(move || {
            for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                if let Some(text) = readable(&String::from_utf8_lossy(&line)) {
                    show(text);
                }
            }
        });
        let mut stdout = BufReader::new(child.stdout.take().context("no stdout")?);
        let value = read(&mut stdout);
        // If `read` stopped early, restic must not wait forever for a reader
        drop(stdout);
        let status = child.wait()?;
        let _ = messages.join();
        let result = if status.success() {
            Ok(())
        } else {
            Err(Failure::from_code(status.code()))
        };
        Ok((value?, result))
    }

    /// Run restic and return its output, or the reason of the failure
    pub fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Vec<u8>> {
        let (out, result) = self.stream(args, |stdout| {
            let mut out = Vec::new();
            stdout.read_to_end(&mut out)?;
            Ok(out)
        })?;
        result?;
        Ok(out)
    }

    /// `restic backup`. With `Failure::Incomplete` there is a snapshot too, so both are returned.
    pub fn backup(&self, args: &[OsString]) -> Result<(Option<Summary>, Result<(), Failure>)> {
        let mut all: Vec<OsString> = ["backup", "--json", "--quiet", "--retry-lock=10m"]
            .map(OsString::from)
            .to_vec();
        all.extend_from_slice(args);
        self.stream(&all, |stdout| {
            let mut summary = None;
            for line in stdout.split(b'\n') {
                if let Ok(s) = serde_json::from_slice::<Summary>(&line?) {
                    summary = Some(s);
                }
            }
            Ok(summary)
        })
    }

    /// Whether the repository exists and the password opens it. Never creates it.
    ///
    /// Restic keeps trying for many minutes, even if the bucket does not exist or the key is
    /// wrong. Here, someone is waiting for the answer.
    pub fn check_access(&self) -> Result<Result<(), Failure>> {
        let quick = Self {
            env: self.env.clone(),
            options: self.options.clone(),
            deadline: self.deadline.min(Instant::now() + ACCESS_TIMEOUT),
        };
        let (sender, messages) = mpsc::channel();
        let (_, result) = quick.stream_messages(
            &["cat", "config", "--json"],
            |stdout| Ok(std::io::copy(stdout, &mut std::io::sink())?),
            move |text| {
                let _ = sender.send(text);
            },
        )?;
        // The other failures say everything, and a missing repository is what `setup` expects
        if let Err(Failure::Other | Failure::Timeout) = result {
            for text in causes(messages) {
                eprintln!("restic: {text}");
            }
        }
        Ok(result)
    }
}

/// The distinct reasons in the messages of restic, without its retries and its interruption
fn causes(messages: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut causes = Vec::new();
    for message in messages {
        if message.starts_with("signal ") || message.contains("context canceled") {
            continue;
        }
        let cause = match message.split_once(", retrying after ") {
            Some((_, rest)) => rest.split_once(": ").map_or(rest, |(_, cause)| cause),
            None => &message,
        };
        if !causes.iter().any(|c| c == cause) {
            causes.push(cause.to_string());
        }
    }
    causes
}

/// Restic reports errors as JSON: keep the message only
fn readable(line: &str) -> Option<String> {
    let line = line.replace("\u{1b}[2K", "");
    let line = line.trim();
    let text = match serde_json::from_str::<serde_json::Value>(line) {
        Ok(json) => json["message"]
            .as_str()
            .or_else(|| json["error"]["message"].as_str())
            .unwrap_or(line)
            .to_string(),
        Err(_) => line.to_string(),
    };
    (!text.is_empty()).then_some(text)
}

/// Text for `--include` that matches this path only
pub fn literal_pattern(path: &str) -> String {
    let mut pattern = String::with_capacity(path.len());
    for c in path.chars() {
        if "*?[]\\".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}

/// Paths for `restic backup`. For a symbolic link, restic only stores the link, so its target is
/// added.
pub fn with_link_targets(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for path in paths {
        all.push(path.clone());
        if path.is_symlink()
            && let Ok(target) = path.canonicalize()
        {
            all.push(target);
        }
    }
    all
}

/// Free space for `path`, in bytes
pub fn free_space(path: &Path) -> Result<u64> {
    let out = Command::new("df")
        .args(["--output=avail", "-B1", "--"])
        .arg(path)
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.lines().nth(1).and_then(|l| l.trim().parse().ok()) {
        Some(bytes) => Ok(bytes),
        None => bail!("could not read the free space of {}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::SAMPLE;

    #[test]
    fn keeps_secrets_out_of_the_arguments_and_clears_the_environment() {
        let config = Config::parse(SAMPLE).unwrap();
        let command = Restic::new(&config).command(&["snapshots"]).unwrap();
        let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
        assert_eq!(
            args[..3],
            ["--foreground", "--signal=INT", "--kill-after=20"]
        );
        assert_eq!(
            args[4..],
            ["restic", "--option=s3.connections=2", "snapshots"]
        );
        let password = command
            .get_envs()
            .find(|(k, _)| *k == "RESTIC_PASSWORD_FILE");
        assert_eq!(password.unwrap().1.unwrap(), "/etc/monknux-backup/password");
        assert!(command.get_envs().all(|(k, _)| k != "RESTIC_PASSWORD"
            && k != "AWS_SECRET_ACCESS_KEY"
            && k != "AWS_ACCESS_KEY_ID"));
    }

    #[test]
    fn never_runs_without_a_time_limit() {
        let mut restic = Restic::new(&Config::parse(SAMPLE).unwrap());
        restic.deadline = Instant::now();
        let error = restic.command(&["snapshots"]).unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&Failure::Timeout));
    }

    // Real output of restic 0.18.0
    #[test]
    fn reads_restic_output() {
        let line = r#"{"message_type":"summary","files_new":1,"data_added":1725,"data_added_packed":1084,"total_files_processed":3,"total_bytes_processed":19,"total_duration":0.76,"snapshot_id":"082f3636"}"#;
        let summary: Summary = serde_json::from_str(line).unwrap();
        assert_eq!(summary.data_added_packed, 1084);
        assert_eq!(
            readable(r#"{"message_type":"exit_error","code":12,"message":"Fatal: wrong password or no key found"}"#).unwrap(),
            "Fatal: wrong password or no key found"
        );
        assert_eq!(
            readable(r#"{"message_type":"error","error":{"message":"failed to save /x.sql"},"during":"archival","item":"/x.sql"}"#).unwrap(),
            "failed to save /x.sql"
        );
        assert_eq!(readable("\u{1b}[2K"), None);
        assert_eq!(Failure::from_code(Some(10)), Failure::NoRepository);
        assert_eq!(Failure::from_code(Some(124)), Failure::Timeout);
        assert_eq!(Failure::from_code(None), Failure::Other);
    }

    #[test]
    fn shows_each_cause_once() {
        let retry = |time: &str| {
            format!(
                "Stat(<config/>) returned error, retrying after {time}: Stat: The specified bucket does not exist"
            )
        };
        let messages = [
            retry("1.15s"),
            retry("1m9.2s"),
            "signal interrupt received, cleaning up".into(),
            "Fatal: unable to open config file: context canceled\nIs there a repository?".into(),
        ];
        assert_eq!(
            causes(messages),
            ["Stat: The specified bucket does not exist"]
        );
        assert_eq!(causes(["Fatal: other".to_string()]), ["Fatal: other"]);
    }

    #[test]
    fn escapes_patterns() {
        assert_eq!(literal_pattern("/a[1]*/f?$HOME"), r"/a\[1\]\*/f\?$HOME");
    }
}
