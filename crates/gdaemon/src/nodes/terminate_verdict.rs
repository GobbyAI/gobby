//! Dormant verdict for a remote node's termination request.

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_agents::runs::TerminalAction;
use gobby_core::admission::py_strip;
use gobby_core::degradation::redact_terminal_output;
use gobby_core::json::python_float_repr;
use uuid::Uuid;

use crate::node_commands::{TerminateBody, TerminateCause};

pub struct TerminationRun<'a> {
    pub id: Uuid,
    pub provider: &'a str,
    pub model: Option<&'a str>,
    pub agent_name: Option<&'a str>,
    pub child_session_id: Option<Uuid>,
    pub terminal_id: Option<&'a str>,
    pub pid: Option<i64>,
    pub started_at: Option<DateTime<Utc>>,
    pub timeout_seconds: Option<f64>,
    pub turns_used: i64,
    pub tool_calls_count: i64,
}

pub struct TerminationSession<'a> {
    pub id: Uuid,
    pub external_id: &'a str,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub last_activity: Option<DateTime<Utc>>,
    pub context_injected: bool,
    pub message_count: i32,
    pub turn_count: i32,
    pub tool_call_count: i32,
    pub transcript_path: Option<&'a str>,
    pub transcript_processed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TerminationVerdict {
    Retry,
    DoNothing,
    End {
        action: TerminalAction,
        reason: String,
    },
}

pub fn classify_termination(
    body: &TerminateBody,
    run: &TerminationRun<'_>,
    session: Option<&TerminationSession<'_>>,
    now: DateTime<Utc>,
    init_timeout_seconds: u64,
) -> TerminationVerdict {
    let detail = redact_terminal_output(&body.detail);
    let pane = redact_terminal_output(&body.pane_tail);
    let session = session.filter(|session| run.child_session_id == Some(session.id));
    let age = run.started_at.map(|started| {
        let elapsed = now.signed_duration_since(started);
        elapsed.num_seconds() as f64 + f64::from(elapsed.subsec_nanos()) / 1_000_000_000.0
    });

    match body.cause {
        TerminateCause::DoomLoop => TerminationVerdict::End {
            action: TerminalAction::Fail,
            reason: "doom loop: dismissed loop prompt 3+ times".into(),
        },
        TerminateCause::ProviderStall => TerminationVerdict::End {
            action: TerminalAction::Fail,
            reason: format!(
                "Provider stall: {detail} (provider={})\n\n{}",
                run.provider,
                py_strip(&pane)
            ),
        },
        TerminateCause::Timeout => timeout_verdict(run, session, age, &pane),
        TerminateCause::InitTimeout => init_verdict(run, session, age, init_timeout_seconds),
    }
}

fn timeout_verdict(
    run: &TerminationRun<'_>,
    session: Option<&TerminationSession<'_>>,
    age: Option<f64>,
    pane: &str,
) -> TerminationVerdict {
    let (Some(age), Some(seconds)) = (age, run.timeout_seconds) else {
        return TerminationVerdict::Retry;
    };
    if seconds == 0.0 || age <= seconds {
        return TerminationVerdict::Retry;
    }
    let (action, reason) = match bootstrap_stall(run, session, age, pane) {
        Some(stall) => (TerminalAction::Fail, stall),
        None => {
            let seconds = if seconds.fract() == 0.0 {
                format!("{seconds:.0}")
            } else {
                python_float_repr(seconds)
            };
            (
                TerminalAction::Timeout,
                format!("Agent exceeded {seconds}s timeout"),
            )
        }
    };
    let reason = if pane.is_empty() {
        reason
    } else {
        let start = pane
            .char_indices()
            .rev()
            .nth(1999)
            .map_or(0, |(offset, _)| offset);
        format!(
            "{reason}\n\n--- Last terminal output ---\n{}",
            &pane[start..]
        )
    };
    TerminationVerdict::End { action, reason }
}

fn init_verdict(
    run: &TerminationRun<'_>,
    session: Option<&TerminationSession<'_>>,
    age: Option<f64>,
    timeout_seconds: u64,
) -> TerminationVerdict {
    let (Some(age), Some(session)) = (age, session) else {
        return TerminationVerdict::Retry;
    };
    let Some(created) = session.created_at else {
        return TerminationVerdict::Retry;
    };
    if session.updated_at.is_none() || age < timeout_seconds as f64 {
        return TerminationVerdict::Retry;
    }
    if session.external_id != session.id.to_string()
        || session.context_injected
        || has_accounting(run, session)
        || session.last_activity.is_some_and(|last| last > created)
    {
        return TerminationVerdict::DoNothing;
    }
    TerminationVerdict::End {
        action: TerminalAction::Fail,
        reason: format!(
            "Provider connection timed out: agent never initialized after {age:.0}s (provider={})",
            run.provider
        ),
    }
}

fn bootstrap_stall(
    run: &TerminationRun<'_>,
    session: Option<&TerminationSession<'_>>,
    age: f64,
    pane: &str,
) -> Option<String> {
    let session = session?;
    if has_accounting(run, session) || py_strip(pane).is_empty() {
        return None;
    }
    // Python's truthy fallback replaces empty strings as well as missing values.
    let model = run
        .model
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown");
    let agent = run
        .agent_name
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown");
    let terminal = run
        .terminal_id
        .filter(|value| !value.is_empty())
        .unwrap_or("none");
    let pid = run
        .pid
        .filter(|pid| *pid != 0)
        .map_or_else(|| "none".to_owned(), |pid| pid.to_string());
    let path = session
        .transcript_path
        .filter(|value| !value.is_empty())
        .unwrap_or("missing");
    let context = if session.context_injected {
        "True"
    } else {
        "False"
    };
    let processed = if session.transcript_processed {
        "True"
    } else {
        "False"
    };
    let created = optional_timestamp(session.created_at);
    let updated = optional_timestamp(session.updated_at);
    Some(format!(
        "Provider bootstrap/accounting stall: terminal output was visible but \
         Gobby session accounting stayed at zero after {age:.0}s \
         (provider={}, model={model}, agent={agent}, run_id={}, \
         child_session_id={}, terminal_id={terminal}, pid={pid}, context_injected={context}, \
         message_count=0, turn_count=0, tool_call_count=0, transcript_path={path}, \
         transcript_processed={processed}, session_created_at={created}, session_updated_at={updated})",
        run.provider, run.id, session.id
    ))
}

fn has_accounting(run: &TerminationRun<'_>, session: &TerminationSession<'_>) -> bool {
    run.turns_used > 0
        || run.tool_calls_count > 0
        || session.message_count > 0
        || session.turn_count > 0
        || session.tool_call_count > 0
}

fn optional_timestamp(time: Option<DateTime<Utc>>) -> String {
    time.map_or_else(
        || "unknown".to_owned(),
        |time| {
            let precision = if time.timestamp_subsec_micros() == 0 {
                SecondsFormat::Secs
            } else {
                SecondsFormat::Micros
            };
            time.to_rfc3339_opts(precision, false)
        },
    )
}
