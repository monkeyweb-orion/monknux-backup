//! `setup` (new repository), `connect` (existing repository), and the recovery kit.

use crate::COMMAND;
use crate::config::{
    CONFIG_DIR, CONFIG_FILE, CREDENTIALS_FILE, Config, Files, Limits, PASSWORD_FILE, Provider,
    Repository, Retention, is_name,
};
use crate::restic::{CACHE_DIR, FILES_TAG, Failure, Restic};
use crate::run::DATABASES;
use crate::state::State;
use crate::system;
use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DEFAULT_PATHS: [&str; 7] = [
    "/etc",
    "/home",
    "/root",
    "/srv",
    "/opt",
    "/usr/local",
    "/var/www",
];
const STAGING_DIR: &str = "/run/monknux-backup-setup";

#[derive(Args)]
pub struct Destination {
    /// Where the backups are stored
    #[arg(long, value_enum)]
    provider: Provider,
    /// Cloudflare account ID (R2)
    #[arg(long)]
    account_id: Option<String>,
    /// Jurisdiction of the bucket, such as `eu` (R2)
    #[arg(long)]
    jurisdiction: Option<String>,
    /// Region of the bucket (S3 and custom)
    #[arg(long)]
    region: Option<String>,
    /// Address of the service, such as https://s3.example.com (custom)
    #[arg(long)]
    endpoint: Option<String>,
    #[arg(long)]
    bucket: String,
    /// Folder inside the bucket [default: the hostname]
    #[arg(long)]
    prefix: Option<String>,
    /// File with the access key, in the format of the AWS credentials file
    #[arg(long, value_name = "FILE")]
    credentials_file: Option<PathBuf>,
    /// File with the repository password
    #[arg(long, value_name = "FILE")]
    password_file: Option<PathBuf>,
}

impl Destination {
    fn repository(&self, host: String) -> Result<Repository> {
        let unused = |name: &str, value: &Option<String>| match value {
            Some(_) => bail!("--{name} does not apply to this provider"),
            None => Ok(()),
        };
        let (endpoint, region) = match self.provider {
            Provider::R2 => {
                unused("region", &self.region)?;
                unused("endpoint", &self.endpoint)?;
                let account = self.account_id.as_deref().unwrap_or_default();
                if account.len() != 32 || !account.chars().all(|c| c.is_ascii_hexdigit()) {
                    bail!("R2 needs --account-id with the 32 characters of the Cloudflare account");
                }
                let jurisdiction = match &self.jurisdiction {
                    Some(j) if is_name(j, "-") => format!(".{j}"),
                    Some(_) => bail!("invalid jurisdiction"),
                    None => String::new(),
                };
                (
                    format!("https://{account}{jurisdiction}.r2.cloudflarestorage.com"),
                    "auto".to_string(),
                )
            }
            Provider::S3 => {
                unused("account-id", &self.account_id)?;
                unused("jurisdiction", &self.jurisdiction)?;
                unused("endpoint", &self.endpoint)?;
                let region = self.region.clone().context("S3 needs --region")?;
                (format!("https://s3.{region}.amazonaws.com"), region)
            }
            Provider::Custom => {
                unused("account-id", &self.account_id)?;
                unused("jurisdiction", &self.jurisdiction)?;
                let endpoint = self
                    .endpoint
                    .clone()
                    .context("this provider needs --endpoint")?;
                let region = self.region.clone().unwrap_or("us-east-1".into());
                (endpoint.trim_end_matches('/').to_string(), region)
            }
        };
        let repository = Repository {
            provider: self.provider,
            endpoint,
            bucket: self.bucket.clone(),
            prefix: match &self.prefix {
                Some(prefix) => prefix.clone(),
                None => system::hostname()?,
            },
            region,
            host,
        };
        repository.validate()?;
        Ok(repository)
    }

    /// The options that lead to the same repository, for the recovery kit
    fn options(&self, repository: &Repository) -> String {
        let provider = match self.provider {
            Provider::R2 => "r2",
            Provider::S3 => "s3",
            Provider::Custom => "custom",
        };
        let mut text = format!("--provider {provider}");
        for (name, value) in [
            ("account-id", &self.account_id),
            ("jurisdiction", &self.jurisdiction),
            ("region", &self.region),
            ("endpoint", &self.endpoint),
        ] {
            if let Some(value) = value {
                text += &format!(" --{name} {value}");
            }
        }
        text + &format!(
            " --bucket {} --prefix {}",
            repository.bucket, repository.prefix
        )
    }
}

/// The secrets wait here, in memory, until everything works
struct Staging(PathBuf);

impl Staging {
    fn new(password: &str, credentials: &str) -> Result<Self> {
        let staging = Self(STAGING_DIR.into());
        system::make_dir(&staging.0, 0o700)?;
        staging.write(PASSWORD_FILE, password)?;
        staging.write(CREDENTIALS_FILE, credentials)?;
        Ok(staging)
    }

    fn write(&self, name: &str, content: &str) -> Result<()> {
        system::write_file(&self.0.join(name), content.as_bytes(), 0o600)
    }

    /// The settings go last: without them, nothing counts as configured
    fn install(&self, config: &Config) -> Result<()> {
        let target = Path::new(CONFIG_DIR);
        system::make_dir(target, 0o700)?;
        for name in [PASSWORD_FILE, CREDENTIALS_FILE] {
            system::write_file(&target.join(name), &fs::read(self.0.join(name))?, 0o600)?;
        }
        let text = format!(
            "# Settings of monknux-backup. See https://github.com/monkeyweb-orion/monknux-backup\n\n{}",
            toml::to_string_pretty(config)?
        );
        system::write_file(&target.join(CONFIG_FILE), text.as_bytes(), 0o600)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn setup(destination: &Destination, recovery_saved: bool) -> Result<()> {
    let interactive = io::stdin().is_terminal();
    if recovery_saved != destination.password_file.is_some() {
        bail!("--recovery-saved and --password-file must be used together");
    }
    if !recovery_saved && !interactive {
        bail!("without a terminal, use --password-file and --recovery-saved");
    }
    let _lock = prepare()?;
    let host = system::hostname()?;
    let repository = destination.repository(host)?;
    warn_about_endpoint(&repository);
    let credentials = read_credentials(destination)?;
    let password = match &destination.password_file {
        Some(file) => read_password(file)?,
        None => system::random_hex(32)?,
    };
    if password.len() < 20 {
        bail!("the repository password must have at least 20 characters");
    }
    let staging = Staging::new(&password, &credentials)?;
    let restic = Restic::with_secrets(&repository, &quick(), &staging.0);

    println!("Checking the access to {}.", repository.url());
    match restic.check_access()? {
        // The only answer that allows creating a repository
        Err(Failure::NoRepository) => {}
        Ok(()) | Err(Failure::WrongPassword) => bail!(
            "there is already a repository at this address: use `connect`, or another --prefix"
        ),
        Err(e) => return Err(access_error(e)),
    }
    if !recovery_saved {
        show_recovery_kit(destination, &repository, &password)?;
    }
    restic
        .run(&["init", "--json"])
        .context("could not create the repository")?;

    let config = detect(repository);
    staging.install(&config)?;
    let mut state = State {
        configured_unix: Some(system::now_unix()),
        ..State::default()
    };
    state.save()?;
    describe(&config);
    system::set_timers(true)?;
    println!(
        "\nBackups are on: every day around 03:00, with a restore test every month.\n\
         Make the first one now: sudo systemctl start --no-block monknux-backup.service\n\
         Then check the result: {COMMAND} status"
    );
    Ok(())
}

pub fn connect(destination: &Destination, host: Option<&str>) -> Result<()> {
    if destination.password_file.is_none() && !io::stdin().is_terminal() {
        bail!("without a terminal, use --password-file and --credentials-file");
    }
    let _lock = prepare()?;
    // The real name is only known after opening the repository
    let mut repository = destination.repository(host.unwrap_or("unknown").to_string())?;
    warn_about_endpoint(&repository);
    let credentials = read_credentials(destination)?;
    let password = match &destination.password_file {
        Some(file) => read_password(file)?,
        None => ask("Repository password (from the recovery kit):")?,
    };
    let staging = Staging::new(&password, &credentials)?;
    let restic = Restic::with_secrets(&repository, &quick(), &staging.0);
    restic.check_access()?.map_err(access_error)?;

    if host.is_none() {
        let out = restic.run(&["snapshots", "--json", "--no-lock"])?;
        repository.host = only_host(&out)?;
    }
    let config = detect(repository);
    config.validate()?;
    staging.install(&config)?;
    let mut state = State {
        configured_unix: Some(system::now_unix()),
        ..State::default()
    };
    state.save()?;
    println!(
        "Connected to the backups of {:?}. Nothing was restored, and daily backups are off.\n\n\
         1. See the backups:  {COMMAND} list\n\
         2. Restore them:     {COMMAND} restore latest --target /var/restore\n\
         3. Check the folders and dumps in {CONFIG_DIR}/{CONFIG_FILE}\n\
         4. When this server replaces the old one, turn backups on:  {COMMAND} enable",
        config.repository.host
    );
    Ok(())
}

/// Checks shared by both commands. Existing settings and passwords are never replaced.
fn prepare() -> Result<fs::File> {
    let lock = system::lock(false)?;
    for name in [CONFIG_FILE, PASSWORD_FILE] {
        let path = Path::new(CONFIG_DIR).join(name);
        if path.try_exists()? {
            bail!(
                "{} already exists. To start again, run `disable` and rename {CONFIG_DIR}: \
                 without its password, the existing backups cannot be opened",
                path.display()
            );
        }
    }
    system::make_dir(Path::new(CACHE_DIR), 0o700)?;
    Ok(lock)
}

fn access_error(failure: Failure) -> anyhow::Error {
    match failure {
        Failure::Timeout | Failure::Other => anyhow!(
            "could not open the storage: check the address, the bucket, and the access key. \
             The bucket must already exist"
        ),
        other => other.into(),
    }
}

/// Restic retries for many minutes. During the setup, someone is waiting.
fn quick() -> Limits {
    Limits {
        upload_kib: 0,
        run_timeout_min: 1,
    }
}

fn warn_about_endpoint(repository: &Repository) {
    let endpoint = &repository.endpoint;
    if endpoint.starts_with("http://") {
        println!("Warning: {endpoint} is not HTTPS. The backups are encrypted anyway.");
    }
    let host = endpoint.rsplit('/').next().unwrap_or_default();
    if let Some((_, port)) = host.rsplit_once(':')
        && port.chars().all(|c| c.is_ascii_digit())
        && port != "443"
    {
        println!(
            "Warning: if the firewall filters outbound traffic, allow TCP port {port} \
             (tcp_out in /etc/fwbull/fwbull.toml)."
        );
    }
}

fn read_password(file: &Path) -> Result<String> {
    let text =
        fs::read_to_string(file).with_context(|| format!("failed to read {}", file.display()))?;
    let password = text.trim_end_matches(['\r', '\n']);
    if password.is_empty() || password.contains(['\r', '\n']) {
        bail!("{} must have the password in a single line", file.display());
    }
    Ok(password.to_string())
}

fn read_credentials(destination: &Destination) -> Result<String> {
    let (id, secret) = match &destination.credentials_file {
        Some(file) => {
            let text = fs::read_to_string(file)
                .with_context(|| format!("failed to read {}", file.display()))?;
            parse_credentials(&text)
                .with_context(|| format!("no access key found in {}", file.display()))?
        }
        None if io::stdin().is_terminal() => (ask("Access key ID:")?, ask("Secret access key:")?),
        None => bail!("without a terminal, use --credentials-file"),
    };
    let valid = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_graphic());
    if !valid(&id) || !valid(&secret) {
        bail!("the access key has invalid characters");
    }
    Ok(format!(
        "[default]\naws_access_key_id = {id}\naws_secret_access_key = {secret}\n"
    ))
}

/// The first access key of an AWS credentials file
fn parse_credentials(text: &str) -> Option<(String, String)> {
    let value = |name: &str| {
        text.lines().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == name).then(|| value.trim().to_string())
        })
    };
    Some((value("aws_access_key_id")?, value("aws_secret_access_key")?))
}

/// Ask on the terminal without showing the answer
fn ask(question: &str) -> Result<String> {
    let out = Command::new("systemd-ask-password")
        .args(["--timeout=0", question])
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .context("failed to run systemd-ask-password")?;
    if !out.status.success() {
        bail!("cancelled");
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

fn show_recovery_kit(
    destination: &Destination,
    repository: &Repository,
    password: &str,
) -> Result<()> {
    println!("{}", recovery_kit(destination, repository, password));
    let end = &password[password.len() - 6..];
    for _ in 0..3 {
        println!("After saving it, type the last 6 characters of the password:");
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            break;
        }
        if line.trim() == end {
            return Ok(());
        }
        println!("They do not match.");
    }
    bail!("the recovery kit was not confirmed: nothing was created");
}

fn recovery_kit(destination: &Destination, repository: &Repository, password: &str) -> String {
    let url = repository.url();
    let host = &repository.host;
    let region = &repository.region;
    let options = destination.options(repository);
    format!(
        "
==================== RECOVERY KIT ====================
Save this text outside this server, for example in a password manager.
Without the password, NOBODY can open the backups. It is shown only once.

Repository: {url}
Region:     {region}
Host:       {host}
Password:   {password}

On a new Monknux OS server, with a new access key:
  {COMMAND} connect {options} --host {host}

On any other Linux, with restic 0.18 or later:
  export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_DEFAULT_REGION={region}
  restic -r {url} snapshots
  restic -r {url} restore latest --host {host} --tag {FILES_TAG} --target ./restore
======================================================
"
    )
}

/// The host of the snapshots, if they all have the same one
fn only_host(snapshots: &[u8]) -> Result<String> {
    #[derive(Deserialize)]
    struct Snapshot {
        hostname: String,
    }
    let hosts: BTreeSet<String> = serde_json::from_slice::<Vec<Snapshot>>(snapshots)?
        .into_iter()
        .map(|s| s.hostname)
        .collect();
    let list: Vec<_> = hosts.into_iter().collect();
    match list.as_slice() {
        [host] => Ok(host.clone()),
        [] => bail!("the repository has no backups: use --host to choose the name of this server"),
        _ => bail!("choose a server with --host: {}", list.join(", ")),
    }
}

/// Settings for what exists on this server
fn detect(repository: Repository) -> Config {
    Config {
        repository,
        files: Files {
            paths: DEFAULT_PATHS
                .iter()
                .map(PathBuf::from)
                .filter(|p| p.exists())
                .collect(),
            exclude: vec!["/home/*/.cache".into(), "/root/.cache".into()],
        },
        dumps: DATABASES
            .iter()
            .filter(|d| d.is_active())
            .map(|d| d.dump())
            .collect(),
        retention: Retention::default(),
        limits: Limits::default(),
    }
}

/// Show what is included and, above all, what is not
fn describe(config: &Config) {
    println!("\nFolders:");
    for path in &config.files.paths {
        println!("  {}", path.display());
    }
    for dump in &config.dumps {
        println!("Database dump: {} ({})", dump.name, dump.command.join(" "));
    }
    for engine in ["docker", "podman"] {
        let format = "--format={{.Names}} {{.Image}}";
        let out = system::output(engine, &["ps", format]).unwrap_or_default();
        for line in String::from_utf8_lossy(&out).lines() {
            if let Some((name, image)) = line.split_once(' ')
                && ["postgres", "mysql", "mariadb", "mongo"]
                    .iter()
                    .any(|d| image.contains(d))
            {
                println!(
                    "NOT included: database in the {engine} container {name}. Add a [[dump]]."
                );
            }
        }
    }
    for volumes in [
        "/var/lib/docker/volumes",
        "/var/lib/containers/storage/volumes",
    ] {
        let used =
            fs::read_dir(volumes).is_ok_and(|entries| entries.flatten().any(|e| e.path().is_dir()));
        if used {
            println!("NOT included: container volumes in {volumes}.");
        }
    }
    println!("To change this, edit {CONFIG_DIR}/{CONFIG_FILE}.");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn destination(provider: Provider) -> Destination {
        Destination {
            provider,
            account_id: None,
            jurisdiction: None,
            region: None,
            endpoint: None,
            bucket: "bucket".into(),
            prefix: Some("srv1".into()),
            credentials_file: None,
            password_file: None,
        }
    }

    #[test]
    fn builds_the_address_of_each_provider() {
        let mut r2 = destination(Provider::R2);
        assert!(r2.repository("h".into()).is_err());
        r2.account_id = Some("0123456789abcdef0123456789abcdef".into());
        r2.jurisdiction = Some("eu".into());
        let repository = r2.repository("h".into()).unwrap();
        assert_eq!(
            repository.url(),
            "s3:https://0123456789abcdef0123456789abcdef.eu.r2.cloudflarestorage.com/bucket/srv1"
        );
        assert_eq!(repository.region, "auto");

        let mut s3 = destination(Provider::S3);
        assert!(s3.repository("h".into()).is_err());
        s3.region = Some("sa-east-1".into());
        assert_eq!(
            s3.repository("h".into()).unwrap().url(),
            "s3:https://s3.sa-east-1.amazonaws.com/bucket/srv1"
        );
        s3.endpoint = Some("https://example.com".into());
        assert!(s3.repository("h".into()).is_err());

        let mut custom = destination(Provider::Custom);
        custom.endpoint = Some("https://s3.example.com:9000/".into());
        assert_eq!(
            custom.repository("h".into()).unwrap().url(),
            "s3:https://s3.example.com:9000/bucket/srv1"
        );
    }

    #[test]
    fn the_kit_has_everything_except_the_access_key() {
        let mut s3 = destination(Provider::S3);
        s3.region = Some("sa-east-1".into());
        let repository = s3.repository("old-host".into()).unwrap();
        let kit = recovery_kit(&s3, &repository, "the-password");
        for expected in [
            "the-password",
            "connect --provider s3 --region sa-east-1 --bucket bucket --prefix srv1 --host old-host",
            "restore latest --host old-host --tag monknux-files",
        ] {
            assert!(kit.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn reads_credentials_and_hosts() {
        let text = "[default]\naws_access_key_id=AKIA\naws_secret_access_key = a/b+c=\n";
        assert_eq!(
            parse_credentials(text),
            Some(("AKIA".into(), "a/b+c=".into()))
        );
        assert_eq!(parse_credentials("[default]\n"), None);
        let one = br#"[{"hostname":"a"},{"hostname":"a"}]"#;
        assert_eq!(only_host(one).unwrap(), "a");
        assert!(only_host(b"[]").is_err());
        assert!(only_host(br#"[{"hostname":"a"},{"hostname":"b"}]"#).is_err());
    }
}
