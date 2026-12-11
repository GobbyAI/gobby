//! Claimed-task reconcile at a session start or turn end (workflows/observers.py:292-388).
//!
//! The dispatch gates the events (observer_dispatch.py:124-135); the reconcile itself has no
//! event gate. Like the task-binding cleanup, it assigns only the keys whose value differs from
//! the held one, as Python's diff persistence would (workflows/hooks.py:838-842).

use serde_json::{Map, Value};
use time::{Date, Month, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use super::{ObserverReads, ObserverResult, Read, TaskRow};
use crate::normalize::segments::truthy;

/// found_work_gate.py:50 `FOUND_WORK_GATE_ARMED_AT_VARIABLE`.
const ARMED_AT: &str = "_found_work_gate_armed_at";
const CLAIMED: &str = "claimed_tasks";
const TASK_CLAIMED: &str = "task_claimed";
const ACTIVE: &str = "active_task_id";

pub(super) async fn observe(
    reads: &dyn ObserverReads,
    variables: &Map<String, Value>,
    session_id: Uuid,
) -> ObserverResult {
    let mut assigned = Map::new();
    // The arm from persisted claim and close links (observers.py:300-311,
    // found_work_gate.py:84-107). Python logs a failed link read and goes on.
    if let Read::Available(links) = reads.session_task_links(session_id).await
        && let Some(earliest) = links
            .iter()
            .filter(|link| matches!(link.action.as_str(), "claimed" | "closed"))
            .filter_map(|link| link.link_created_at)
            .min()
        && !variables.get(ARMED_AT).is_some_and(is_arm_time)
    {
        assigned.insert(ARMED_AT.into(), Value::String(isoformat_utc(earliest)));
    }
    // `dict(variables.get("claimed_tasks") or {})` (:313). Python's `dict()` also takes a
    // truthy list of pairs and raises on other truthy values; natively any truthy non-object
    // fails the observer. Unpinned.
    let held = match variables.get(CLAIMED) {
        Some(Value::Object(held)) => held.clone(),
        Some(value) if truthy(value) => return ObserverResult::Failed,
        _ => Map::new(),
    };
    let owner = session_id.to_string();
    let mut sole = None;
    let claimed = if held.is_empty() {
        // The rebuild from the session's owned tasks (:364-384). The read raises on a store
        // error (:370-371).
        let tasks = match reads.claimed_tasks_of(session_id).await {
            Read::Available(tasks) => tasks,
            Read::Missing => Vec::new(),
            Read::Unavailable => return ObserverResult::Failed,
        };
        let rebuilt: Map<String, Value> = tasks
            .iter()
            .map(|task| (task.id.clone(), Value::String(task_ref(task))))
            .collect();
        // A sole claim is the active one (:376-378).
        if rebuilt.len() == 1 {
            sole = rebuilt.keys().next().cloned();
        }
        rebuilt
    } else {
        // The prune (:328-363): a store error raises; a task that is gone, closed or another
        // session's drops out.
        let mut kept = Map::new();
        for (task_id, held_ref) in held {
            match reads.task(&task_id).await {
                Read::Available(task) if claimed_by(&task, &owner) => {
                    kept.insert(task_id, held_ref);
                }
                Read::Unavailable => return ObserverResult::Failed,
                Read::Available(_) | Read::Missing => {}
            }
        }
        kept
    };
    // `active_task_id_for_edit` (task_claim_state.py:299-308).
    let candidate = match &sole {
        Some(task_id) => Some(task_id.as_str()),
        None => variables.get(ACTIVE).and_then(Value::as_str),
    };
    let active = candidate
        .filter(|task_id| claimed.contains_key(*task_id))
        .map_or(Value::Null, |task_id| Value::String(task_id.into()));
    let task_claimed = Value::Bool(!claimed.is_empty());
    for (key, value) in [
        (CLAIMED, Value::Object(claimed)),
        (TASK_CLAIMED, task_claimed),
        (ACTIVE, active),
    ] {
        if variables.get(key) != Some(&value) {
            assigned.insert(key.into(), value);
        }
    }
    if assigned.is_empty() {
        ObserverResult::Unchanged
    } else {
        ObserverResult::Changed(assigned)
    }
}

/// `is_task_claimed_by_session` (tasks/state_semantics.py:175-177): open, and owned by this
/// session.
fn claimed_by(task: &TaskRow, owner: &str) -> bool {
    task.closed_at.is_none() && task.claimed_by_session_id.as_deref() == Some(owner)
}

/// `f"#{task.seq_num}" if task.seq_num else task.id[:8]` (:375).
fn task_ref(task: &TaskRow) -> String {
    match task.seq_num {
        Some(seq_num) if seq_num != 0 => format!("#{seq_num}"),
        _ => task.id.chars().take(8).collect(),
    }
}

/// Python's `datetime.isoformat()` of a UTC time: microseconds only when non-zero.
fn isoformat_utc(at: OffsetDateTime) -> String {
    let at = at.to_offset(UtcOffset::UTC);
    let fraction = match at.microsecond() {
        0 => String::new(),
        micros => format!(".{micros:06}"),
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}+00:00",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
    )
}

/// Whether a held arm is a valid time (found_work_gate.py:55-68): a string that, with `Z` read
/// as `+00:00`, is `YYYY-MM-DD`, then `T` or a space and `HH:MM:SS`, an optional fraction and an
/// optional `±HH:MM` offset. `datetime.fromisoformat` reads more shapes than this. Unpinned.
fn is_arm_time(value: &Value) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    let text = text.replace('Z', "+00:00");
    let bytes = text.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return false;
    }
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        digits(&bytes[0..4]),
        digits(&bytes[5..7]),
        digits(&bytes[8..10]),
        digits(&bytes[11..13]),
        digits(&bytes[14..16]),
        digits(&bytes[17..19]),
    ) else {
        return false;
    };
    let (Ok(month), Ok(day)) = (u8::try_from(month), u8::try_from(day)) else {
        return false;
    };
    let valid_date = year >= 1
        && Month::try_from(month)
            .is_ok_and(|month| Date::from_calendar_date(i32::from(year), month, day).is_ok());
    if !valid_date || hour > 23 || minute > 59 || second > 59 {
        return false;
    }
    let mut rest = &bytes[19..];
    if let Some(fraction) = rest.strip_prefix(b".") {
        let width = fraction
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if width == 0 {
            return false;
        }
        rest = &fraction[width..];
    }
    match rest {
        [] => true,
        [b'+' | b'-', h0, h1, b':', m0, m1] => matches!(
            (digits(&[*h0, *h1]), digits(&[*m0, *m1])),
            (Some(hours), Some(minutes)) if hours <= 23 && minutes <= 59
        ),
        _ => false,
    }
}

/// ASCII digits as a number; `None` on any other byte. Callers pass at most four digits.
fn digits(bytes: &[u8]) -> Option<u16> {
    bytes.iter().try_fold(0_u16, |number, byte| {
        byte.is_ascii_digit()
            .then(|| number * 10 + u16::from(byte - b'0'))
    })
}
