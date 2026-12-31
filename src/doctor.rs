//! Checks for `monknuxctl doctor`, printed by the program in `/usr/libexec/monknux/doctor.d`.
//!
//! The contract is in `docs/DOCTOR-CHECKS.md` of Monknux OS. Monitoring tools use the IDs, so they
//! must not change.

use crate::state::{Health, Note, State};
use crate::system::ago;
use anyhow::Result;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Output {
    schema_version: u32,
    checks: Vec<Check>,
}

#[derive(Debug, Serialize)]
struct Check {
    id: &'static str,
    /// `ok`, `warn`, or `fail`
    status: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'static str>,
}

const DETAILS: &str = "Run `monknuxctl backup status` for details.";

/// `state` is the result of `State::read`. Without a state, the backups were never set up, and
/// there is nothing to check.
pub fn checks(state: Result<Option<State>>, enabled: bool, now: u64) -> Output {
    let checks = match state {
        Ok(None) => vec![],
        Ok(Some(state)) => from_state(&state, enabled, now),
        Err(e) => vec![Check {
            id: "last_run",
            status: "warn",
            message: format!("Could not read the last results: {e:#}"),
            hint: Some("Run `sudo monknuxctl backup run` to back up now and write them again."),
        }],
    };
    Output {
        schema_version: 1,
        checks,
    }
}

fn from_state(state: &State, enabled: bool, now: u64) -> Vec<Check> {
    // Without the timers, old backups are expected: that alone is not a failure
    let late = state.late(now).map(|(level, text)| {
        let limit = if enabled {
            Health::Failure
        } else {
            Health::Warning
        };
        (level.min(limit), text)
    });
    let last_backup = state
        .last_success_unix
        .map_or("No complete backup yet".to_string(), |t| {
            format!("Last complete backup: {}", ago(t, now))
        });
    let last_test = state
        .last_verify
        .as_ref()
        .map_or("No restore test yet".to_string(), |v| {
            format!("Last restore test: passed, {}", ago(v.finished_unix, now))
        });
    vec![
        if enabled {
            check("schedule", vec![], "Daily backups are on".into(), DETAILS)
        } else {
            let off = "daily backups or monthly restore tests are off";
            check(
                "schedule",
                vec![(Health::Warning, off.into())],
                String::new(),
                "Run `sudo monknuxctl backup enable` to turn them on.",
            )
        },
        check(
            "last_run",
            late.into_iter().chain(state.last_result(now)).collect(),
            last_backup,
            DETAILS,
        ),
        check(
            "restore_test",
            state.restore_test(now).into_iter().collect(),
            last_test,
            "Run `sudo monknuxctl backup verify` to test now.",
        ),
    ]
}

/// The worst of the notes, with the text of all of them, or `good` without any
fn check(id: &'static str, notes: Vec<Note>, good: String, hint: &'static str) -> Check {
    let Some(worst) = notes.iter().map(|(level, _)| *level).max() else {
        return Check {
            id,
            status: "ok",
            message: good,
            hint: None,
        };
    };
    let texts: Vec<String> = notes.into_iter().map(|(_, text)| text).collect();
    let mut message = texts.join("; ");
    message[..1].make_ascii_uppercase();
    Check {
        id,
        status: match worst {
            Health::Ok => "ok",
            Health::Warning => "warn",
            Health::Failure => "fail",
        },
        message,
        hint: Some(hint),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Outcome, Run, Verification};
    use anyhow::anyhow;

    const DAY: u64 = 86_400;

    fn state(result: Outcome, verified: bool) -> State {
        State {
            configured_unix: Some(0),
            last_success_unix: Some(100 * DAY),
            last_run: Some(Run {
                started_unix: 100 * DAY,
                finished_unix: None,
                result,
                uploaded_bytes: 0,
                messages: vec!["files: private detail".into()],
            }),
            last_verify: Some(Verification {
                finished_unix: 100 * DAY,
                ok: verified,
                messages: vec![],
            }),
            ..State::default()
        }
    }

    fn statuses(state: &State, enabled: bool, day: u64) -> Vec<&'static str> {
        from_state(state, enabled, day * DAY + 3600)
            .iter()
            .map(|c| c.status)
            .collect()
    }

    #[test]
    fn has_no_checks_before_the_setup_and_a_warning_for_a_damaged_state() {
        let text = |state| serde_json::to_string(&checks(state, false, 0)).unwrap();
        assert_eq!(text(Ok(None)), r#"{"schema_version":1,"checks":[]}"#);
        assert!(text(Err(anyhow!("damaged"))).contains(r#""id":"last_run","status":"warn""#));
    }

    #[test]
    fn reports_each_problem_in_its_check() {
        let good = state(Outcome::Success, true);
        assert_eq!(statuses(&good, true, 100), ["ok", "ok", "ok"]);
        assert_eq!(statuses(&good, true, 102), ["ok", "warn", "ok"]);
        assert_eq!(statuses(&good, true, 107), ["ok", "fail", "ok"]);
        assert_eq!(statuses(&good, true, 146), ["ok", "fail", "warn"]);
        let failed = state(Outcome::Failed, false);
        assert_eq!(statuses(&failed, true, 100), ["ok", "fail", "fail"]);
        let partial = state(Outcome::Partial, true);
        assert_eq!(statuses(&partial, true, 100), ["ok", "warn", "ok"]);
    }

    #[test]
    fn old_backups_do_not_fail_while_the_timers_are_off() {
        let good = state(Outcome::Success, true);
        assert_eq!(statuses(&good, false, 107), ["warn", "warn", "ok"]);
        let failed = state(Outcome::Failed, true);
        assert_eq!(statuses(&failed, false, 107), ["warn", "fail", "ok"]);
    }

    #[test]
    fn messages_are_readable_and_leave_out_the_details() {
        let checks = from_state(&state(Outcome::Failed, true), true, 107 * DAY);
        assert_eq!(
            checks[1].message,
            "Last complete backup: 7 days ago; the last backup failed"
        );
        assert_eq!(checks[1].hint, Some(DETAILS));
        assert_eq!(checks[2].message, "Last restore test: passed, 7 days ago");
        let new = State {
            configured_unix: Some(0),
            ..State::default()
        };
        let checks = from_state(&new, true, 3600);
        assert_eq!(checks[1].message, "No complete backup yet");
        assert_eq!(checks[2].message, "No restore test yet");
        assert!(checks.iter().all(|c| c.status == "ok"));
    }
}
