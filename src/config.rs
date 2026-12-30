//! `/etc/monknux-backup/backup.toml`

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

pub const CONFIG_DIR: &str = "/etc/monknux-backup";
pub const CONFIG_FILE: &str = "backup.toml";
pub const CREDENTIALS_FILE: &str = "credentials";
pub const PASSWORD_FILE: &str = "password";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// Cloudflare R2
    R2,
    /// Amazon S3
    S3,
    /// Another S3-compatible service
    Custom,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub repository: Repository,
    pub files: Files,
    #[serde(default)]
    pub retention: Retention,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default, rename = "dump")]
    pub dumps: Vec<Dump>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    pub provider: Provider,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    /// Name of this server in the snapshots. It stays the same if the hostname changes.
    pub host: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Files {
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// The output of a command, stored without touching the disk
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dump {
    pub name: String,
    pub user: String,
    pub command: Vec<String>,
    /// Text near the end of a complete dump, checked by `verify`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_marker: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Retention {
    pub daily: u32,
    pub weekly: u32,
    pub monthly: u32,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            daily: 7,
            weekly: 4,
            monthly: 6,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// KiB per second; 0 means no limit
    pub upload_kib: u32,
    pub run_timeout_min: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            upload_kib: 0,
            run_timeout_min: 360,
        }
    }
}

/// `setup` has not run yet
#[derive(Debug)]
pub struct NotConfigured;

impl fmt::Display for NotConfigured {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("backups are not configured yet: run `setup` first")
    }
}

impl std::error::Error for NotConfigured {}

impl Config {
    pub fn load() -> Result<Self> {
        let path = Path::new(CONFIG_DIR).join(CONFIG_FILE);
        if !path.try_exists()? {
            return Err(NotConfigured.into());
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        self.repository.validate()?;
        if self.files.paths.is_empty() {
            bail!("files.paths is empty");
        }
        for path in &self.files.paths {
            let virtual_fs = ["/proc", "/sys", "/dev", "/run"];
            if !path.is_absolute()
                || path == Path::new("/")
                || virtual_fs.iter().any(|v| path.starts_with(v))
            {
                bail!("files.paths: {} cannot be backed up", path.display());
            }
        }
        for (i, dump) in self.dumps.iter().enumerate() {
            let name = &dump.name;
            if name == "files" || !is_name(name, "-_") {
                bail!("dump name {name:?} is not valid: use letters, digits, '-' and '_'");
            }
            if self.dumps[..i].iter().any(|d| d.name == *name) {
                bail!("dump {name:?} is defined twice");
            }
            if !is_name(&dump.user, "-_.") {
                bail!("dump {name:?}: invalid user");
            }
            if dump.command.first().is_none_or(String::is_empty) {
                bail!("dump {name:?}: the command is empty");
            }
        }
        let keep = &self.retention;
        if keep.daily == 0 && keep.weekly == 0 && keep.monthly == 0 {
            bail!("retention would delete every backup: keep at least one");
        }
        if !(1..=10_080).contains(&self.limits.run_timeout_min) {
            bail!("limits.run_timeout_min must be between 1 and 10080 (one week)");
        }
        Ok(())
    }
}

impl Repository {
    /// The address as restic expects it
    pub fn url(&self) -> String {
        format!("s3:{}/{}/{}", self.endpoint, self.bucket, self.prefix)
    }

    pub fn validate(&self) -> Result<()> {
        let host = self
            .endpoint
            .strip_prefix("https://")
            .or_else(|| self.endpoint.strip_prefix("http://"))
            .unwrap_or_default();
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c))
        {
            bail!("the endpoint must look like https://s3.example.com, without a path");
        }
        if !(3..=63).contains(&self.bucket.len()) || !is_name(&self.bucket, "-._") {
            bail!("invalid bucket name {:?}", self.bucket);
        }
        if !self.prefix.split('/').all(|part| is_name(part, "-._")) {
            bail!("invalid prefix {:?}", self.prefix);
        }
        if !is_name(&self.region, "-") {
            bail!("invalid region {:?}", self.region);
        }
        if !is_name(&self.host, "-._") {
            bail!("invalid host {:?}", self.host);
        }
        Ok(())
    }
}

/// ASCII letters and digits, plus `extra` characters after the first one
pub fn is_name(text: &str, extra: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const SAMPLE: &str = r#"
[repository]
provider = "r2"
endpoint = "https://0123456789abcdef0123456789abcdef.r2.cloudflarestorage.com"
bucket = "backup-srv1"
prefix = "srv1"
region = "auto"
host = "srv1"

[files]
paths = ["/etc", "/home"]
exclude = ["/home/*/.cache"]

[[dump]]
name = "postgresql"
user = "postgres"
command = ["pg_dumpall"]
"#;

    #[test]
    fn reads_the_file_with_defaults_and_writes_it_back() {
        let config = Config::parse(SAMPLE).unwrap();
        assert_eq!(
            config.repository.url(),
            "s3:https://0123456789abcdef0123456789abcdef.r2.cloudflarestorage.com/backup-srv1/srv1"
        );
        assert_eq!(config.retention, Retention::default());
        assert_eq!(config.limits.run_timeout_min, 360);
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(Config::parse(&text).unwrap(), config);
    }

    #[test]
    fn rejects_unsafe_or_mistyped_values() {
        for (from, to) in [
            ("\"/etc\"", "\"etc\""),
            ("\"/etc\"", "\"/\""),
            ("\"/etc\"", "\"/proc/1\""),
            ("https://", "ftp://"),
            ("storage.com", "storage.com/path"),
            ("https://", "https://user:pass@"),
            ("backup-srv1", "ab"),
            ("prefix = \"srv1\"", "prefix = \"../other\""),
            ("prefix = \"srv1\"", "prefix = \"\""),
            ("host = \"srv1\"", "host = \"--x\""),
            ("name = \"postgresql\"", "name = \"a b\""),
            ("name = \"postgresql\"", "name = \"files\""),
            ("[\"pg_dumpall\"]", "[]"),
            ("exclude =", "excludes ="),
            (
                "[files]",
                "[retention]\ndaily = 0\nweekly = 0\nmonthly = 0\n[files]",
            ),
            ("[files]", "[limits]\nrun_timeout_min = 0\n[files]"),
        ] {
            let text = SAMPLE.replace(from, to);
            assert_ne!(text, SAMPLE);
            assert!(Config::parse(&text).is_err(), "accepted {to}");
        }
    }
}
