mod config;
mod doctor;
mod restic;
mod restore;
mod run;
mod setup;
mod state;
mod system;
mod verify;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use config::NotConfigured;
use setup::Destination;
use state::{Health, Outcome, State};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

/// How people run this program, for messages
pub const COMMAND: &str = "sudo /usr/libexec/monknux/monknux-backup";

/// Encrypted off-server backups for Monknux OS, with automatic restore tests.
///
/// Exit status: 0 on success, 1 on error, 2 on wrong usage or if not configured, 3 if the backup
/// is incomplete.
#[derive(Parser)]
#[command(name = "monknux-backup", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a repository and turn on daily backups
    Setup {
        #[command(flatten)]
        destination: Destination,
        /// Confirm that the password of --password-file is also saved outside this server
        #[arg(long)]
        recovery_saved: bool,
    },
    /// Use an existing repository, for example to restore it on a new server
    Connect {
        #[command(flatten)]
        destination: Destination,
        /// Name of the server in the backups, if the repository has several
        #[arg(long)]
        host: Option<String>,
    },
    /// Back up now
    Run {
        /// Only show what would be uploaded
        #[arg(long)]
        dry_run: bool,
        #[arg(long, hide = true)]
        wait: bool,
    },
    /// Show the last results, without network access
    ///
    /// Exit status: 0 if all is well, 1 on failure, 2 if not configured, 3 if something needs
    /// attention.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Print the checks for `monknuxctl doctor`
    #[command(hide = true)]
    DoctorChecks,
    /// List the backups
    List {
        #[arg(long)]
        json: bool,
    },
    /// Test that the backups can be restored
    Verify {
        #[arg(long, hide = true)]
        wait: bool,
    },
    /// Restore into an empty folder
    Restore {
        /// `latest`, or an ID from `list`
        snapshot: String,
        #[arg(long, value_name = "DIR")]
        target: PathBuf,
        /// Restore only this path (can be repeated; accepts patterns)
        #[arg(long, value_name = "PATH")]
        include: Vec<String>,
        /// `files`, or the name of a dump. Only used with `latest`
        #[arg(long, default_value = "files")]
        source: String,
    },
    /// Turn on daily backups and monthly restore tests
    Enable,
    /// Turn them off. Existing backups are kept
    Disable,
}

fn main() -> ExitCode {
    match execute(Cli::parse().command) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            // `monknux-backup list | head` closes the pipe early
            let closed = e
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe);
            if !closed {
                eprintln!("Error: {e:#}");
            }
            ExitCode::from(if e.is::<NotConfigured>() { 2 } else { 1 })
        }
    }
}

fn execute(command: Command) -> Result<u8> {
    match command {
        Command::Status { json } => return status(json),
        Command::DoctorChecks => {
            let enabled = system::timers_enabled();
            let output = doctor::checks(State::read(), enabled, system::now_unix());
            print(&(serde_json::to_string_pretty(&output)? + "\n"))?;
            return Ok(0);
        }
        _ => {}
    }
    system::require_root()?;
    match command {
        Command::Setup {
            destination,
            recovery_saved,
        } => setup::setup(&destination, recovery_saved)?,
        Command::Connect { destination, host } => setup::connect(&destination, host.as_deref())?,
        Command::Run { dry_run, wait } => {
            return Ok(match run::run(dry_run, wait)? {
                Outcome::Success => 0,
                Outcome::Partial => 3,
                Outcome::Started | Outcome::Failed => 1,
            });
        }
        Command::Status { .. } | Command::DoctorChecks => unreachable!("handled above"),
        Command::List { json } => print(&restore::list(json)?)?,
        Command::Verify { wait } => {
            if !verify::verify(wait)? {
                bail!("the restore test failed");
            }
            println!("The backups can be restored.");
        }
        Command::Restore {
            snapshot,
            target,
            include,
            source,
        } => restore::restore(&snapshot, &target, &include, &source)?,
        Command::Enable => {
            config::Config::load()?;
            system::set_timers(true)?;
            println!("Daily backups and monthly restore tests are on.");
        }
        Command::Disable => {
            system::set_timers(false)?;
            println!("Daily backups and monthly restore tests are off. Existing backups are kept.");
        }
    }
    Ok(0)
}

fn print(text: &str) -> Result<()> {
    Ok(io::stdout().lock().write_all(text.as_bytes())?)
}

fn status(json: bool) -> Result<u8> {
    let state = State::load();
    let configured = state.configured_unix.is_some();
    let now = system::now_unix();
    let (mut health, mut notes) = state.health(now);
    let enabled = system::timers_enabled();
    if configured && !enabled {
        health = health.max(Health::Warning);
        notes.push("daily backups are off".into());
    }
    let code = match (configured, health) {
        (false, _) => 2,
        (_, Health::Ok) => 0,
        (_, Health::Warning) => 3,
        (_, Health::Failure) => 1,
    };
    if json {
        let mut value = serde_json::to_value(&state)?;
        value["schema_version"] = 1.into();
        value["configured"] = configured.into();
        value["enabled"] = enabled.into();
        value["health"] = if configured {
            serde_json::to_value(health)?
        } else {
            serde_json::Value::Null
        };
        value["notes"] = notes.into();
        print(&(serde_json::to_string_pretty(&value)? + "\n"))?;
        return Ok(code);
    }
    if !configured {
        print("Backups are not configured yet: run `setup` first.\n")?;
        return Ok(code);
    }
    let when = |time: Option<u64>| time.map_or("never".to_string(), |t| system::ago(t, now));
    let mut text = format!("Last complete backup: {}\n", when(state.last_success_unix));
    if let Some(run) = &state.last_run {
        let result = match run.result {
            Outcome::Started => "started, not finished",
            Outcome::Success => "complete",
            Outcome::Partial => "incomplete",
            Outcome::Failed => "FAILED",
        };
        text += &format!(
            "Last attempt:         {result}, {}, {} uploaded\n",
            when(Some(run.started_unix)),
            system::human_bytes(run.uploaded_bytes)
        );
        for message in &run.messages {
            text += &format!("  - {message}\n");
        }
    }
    match &state.last_verify {
        Some(v) => {
            let result = if v.ok { "passed" } else { "FAILED" };
            text += &format!(
                "Last restore test:    {result}, {}\n",
                when(Some(v.finished_unix))
            );
            for message in &v.messages {
                text += &format!("  - {message}\n");
            }
        }
        None => text += "Last restore test:    never\n",
    }
    for note in &notes {
        text += &format!("Attention: {note}\n");
    }
    print(&text)?;
    Ok(code)
}
