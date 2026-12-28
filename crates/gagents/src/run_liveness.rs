//! The liveness keys a listed run carries, as Python's `liveness_from_row` derives them
//! (src/gobby/storage/agents/_liveness.py:29-73) from the list query's child, attention,
//! coordination and subscription columns (src/gobby/storage/agents/_selectors.py:130-157).

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde_json::{Map, Value, json};

use crate::attention::parse_turn_start;

/// A run whose last progress is at least this old, with nothing it waits on, is suspected
/// stalled (_liveness.py:14).
const STALL_SECONDS: f64 = 600.0;
/// An open tool call younger than this counts as progress (_liveness.py:17).
const OPEN_TOOL_TRUST: TimeDelta = TimeDelta::seconds(7200);
/// The lifecycle wait kinds, in Python's precedence (_liveness.py:39).
const LIFECYCLE_WAITS: [&str; 3] = ["input", "approval", "handoff"];
/// The run statuses a stall applies to (`ACTIVE_AGENT_RUN_STATUSES`, _constants.py:44).
const ACTIVE: [&str; 3] = ["queued", "pending", "running"];

/// The columns one listed run's liveness reads.
pub(crate) struct LivenessInputs<'a> {
    pub status: Option<&'a str>,
    pub child_status: Option<String>,
    pub child_activity: Option<DateTime<Utc>>,
    pub lifecycle: Option<Value>,
    pub coordination_wait: bool,
    pub parent_wait: bool,
    pub agent_wait: bool,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Insert the six liveness keys into a listed run, judged at `now`.
pub(crate) fn insert_liveness(
    listed: &mut Map<String, Value>,
    inputs: LivenessInputs<'_>,
    now: DateTime<Utc>,
) {
    // Python reads a child's lifecycle and activity only when the child has a status.
    let child = inputs.child_status.is_some();
    let lifecycle = inputs
        .lifecycle
        .as_ref()
        .and_then(|payload| payload.get("turn_lifecycle"))
        .filter(|raw| raw.is_object())
        .filter(|_| child);
    let kinds: Vec<&str> = lifecycle
        .and_then(|raw| raw.get("outstanding_wait_tokens"))
        .and_then(Value::as_array)
        .map(|waits| waits.iter().filter_map(lifecycle_wait).collect())
        .unwrap_or_default();
    let wait_kind = LIFECYCLE_WAITS
        .into_iter()
        .find(|kind| kinds.contains(kind))
        .or(match child {
            true if inputs.coordination_wait => Some("coordination"),
            true if inputs.agent_wait => Some("agent"),
            _ => None,
        });
    let activity = inputs.child_activity.filter(|_| child);
    // A resumed child may outlive this run; its later activity is not this run's progress.
    let activity = match (activity, inputs.completed_at) {
        (Some(activity), Some(completed)) => Some(activity.min(completed)),
        (activity, _) => activity,
    };
    let progress = [inputs.started_at, activity].into_iter().flatten().max();
    let age = progress.map(|progress| seconds(now - progress).max(0.0));
    let in_open_tool = lifecycle
        .and_then(|raw| raw.get("open_tools"))
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools
                .iter()
                .filter_map(open_tool_start)
                .any(|started| now - started < OPEN_TOOL_TRUST)
        });
    let stall = inputs.status.is_some_and(|status| ACTIVE.contains(&status))
        && wait_kind.is_none()
        && !in_open_tool
        && age.is_some_and(|age| age >= STALL_SECONDS);
    listed.insert("child_status".into(), json!(inputs.child_status));
    listed.insert("wait_kind".into(), json!(wait_kind));
    listed.insert(
        "blocked_on_parent".into(),
        json!(child.then_some(inputs.parent_wait)),
    );
    listed.insert("last_progress_at".into(), json!(progress.map(isoformat)));
    listed.insert("progress_age_seconds".into(), json!(age));
    listed.insert("stall_suspected".into(), json!(stall));
}

/// `OutstandingWait.from_value`'s kind for a well-formed wait (turn_lifecycle.py:80-97).
fn lifecycle_wait(wait: &Value) -> Option<&'static str> {
    wait.get("token")?.as_str()?;
    let kind = wait.get("kind")?.as_str()?;
    LIFECYCLE_WAITS.into_iter().find(|known| *known == kind)
}

/// An `[id, started]` pair's start, as `_open_tools` keeps it (turn_lifecycle.py:242-256).
fn open_tool_start(entry: &Value) -> Option<DateTime<Utc>> {
    let [id, started] = entry.as_array()?.as_slice() else {
        return None;
    };
    id.as_str()?;
    // `parse_stored_datetime`'s forms, legacy naive ones included (datetime.py:28-42).
    parse_turn_start(started.as_str()?)
}

fn seconds(delta: TimeDelta) -> f64 {
    delta
        .num_microseconds()
        .map_or(delta.num_seconds() as f64, |micros| micros as f64 / 1e6)
}

/// Python's `isoformat()` of an aware UTC time: `+00:00`, microseconds only when nonzero.
pub(crate) fn isoformat(time: DateTime<Utc>) -> String {
    let precision = if time.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(precision, false)
}

#[cfg(test)]
#[path = "run_liveness/tests.rs"]
mod tests;
