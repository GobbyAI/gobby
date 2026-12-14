//! Claimed-task reconcile at a session start or turn end (workflows/observers.py:292-388),
//! with its lineage preservation (:391-493).
//!
//! The dispatch gates the events (observer_dispatch.py:124-135); the reconcile itself has no
//! event gate. Like the task-binding cleanup, it assigns only the keys whose value differs from
//! the held one, as Python's diff persistence would (workflows/hooks.py:838-842).

use serde_json::{Map, Value};
use time::{Date, Month, OffsetDateTime, Time, UtcOffset};
use uuid::Uuid;

use super::extra_skills::refresh;
use super::reads::ReadDeadline;
use super::{ClaimRepair, ObserverRead, ObserverReads, ObserverResult, SessionRow, TaskRow};
use crate::normalize::segments::truthy;

/// found_work_gate.py:50 `FOUND_WORK_GATE_ARMED_AT_VARIABLE`.
pub(super) const ARMED_AT: &str = "_found_work_gate_armed_at";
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
    let Ok(links) = reads.session_task_links(session_id).await.check_deadline() else {
        return ObserverResult::Deadline;
    };
    if let ObserverRead::Available(links) = links
        && let Some(earliest) = links
            .iter()
            .filter(|link| matches!(link.action.as_str(), "claimed" | "closed"))
            .filter_map(|link| link.link_created_at)
            .min()
        && variables.get(ARMED_AT).and_then(arm_time).is_none()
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
            ObserverRead::Available(tasks) => tasks,
            ObserverRead::Missing => Vec::new(),
            ObserverRead::Unavailable => return ObserverResult::Failed,
            ObserverRead::Deadline => return ObserverResult::Deadline,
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
        // session's drops out, unless the lineage preservation keeps another session's claim.
        let mut kept = Map::new();
        for (task_id, held_ref) in held {
            let keep = match reads.task(&task_id).await {
                ObserverRead::Available(task) if claimed_by(&task, &owner) => true,
                ObserverRead::Available(task) => {
                    match preserve_lineage_claim(reads, &task, session_id).await {
                        Ok(keep) => keep,
                        Err(ReadDeadline) => return ObserverResult::Deadline,
                    }
                }
                ObserverRead::Missing => false,
                ObserverRead::Unavailable => return ObserverResult::Failed,
                ObserverRead::Deadline => return ObserverResult::Deadline,
            };
            if keep {
                kept.insert(task_id, held_ref);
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
    let claimed = Value::Object(claimed);
    // The extra-skill refresh over the reconciled claims (:388).
    let Ok(refreshed) = refresh(reads, variables, Some(&claimed)).await else {
        return ObserverResult::Deadline;
    };
    let values = [
        (CLAIMED.to_owned(), claimed),
        (TASK_CLAIMED.to_owned(), task_claimed),
        (ACTIVE.to_owned(), active),
    ];
    for (key, value) in values.into_iter().chain(refreshed) {
        if variables.get(&key) != Some(&value) {
            assigned.insert(key, value);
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

/// `_preserve_lineage_claim` (:391-444): another session's live claim stays when that owner
/// shares this session's lineage and terminal, and this session takes it by force and links
/// it. Python logs a failed claim or link and keeps the claim (:406-443); both fail as one
/// `Unavailable` (ruling 296421b5).
async fn preserve_lineage_claim(
    reads: &dyn ObserverReads,
    task: &TaskRow,
    session_id: Uuid,
) -> Result<bool, ReadDeadline> {
    // `is_task_actively_claimed(task, owner)` (tasks/state_semantics.py:166-172): a named
    // owner, and the task open and not escalated.
    let Some(owner) = task
        .claimed_by_session_id
        .as_deref()
        .filter(|owner| !owner.is_empty())
    else {
        return Ok(false);
    };
    if task.closed_at.is_some() || task.is_escalated || task.escalated_at.is_some() {
        return Ok(false);
    }
    // An owner that is not a session id shares no lineage (ruling S2).
    let Ok(owner_id) = Uuid::parse_str(owner) else {
        return Ok(false);
    };
    if !sessions_share_lineage(reads, owner, owner_id, session_id).await? {
        return Ok(false);
    }
    if reads
        .claim_task(&task.id, session_id, owner_id)
        .await
        .check_deadline()?
        == ObserverRead::Available(ClaimRepair::Stale)
    {
        return Ok(false);
    }
    reads
        .link_task(session_id, &task.id, "claimed")
        .await
        .check_deadline()?;
    Ok(true)
}

/// `_sessions_share_lineage` (:447-493): related by the parent chain or a parent link, and on
/// one terminal.
async fn sessions_share_lineage(
    reads: &dyn ObserverReads,
    owner: &str,
    owner_id: Uuid,
    session_id: Uuid,
) -> Result<bool, ReadDeadline> {
    // Python asks both directions and counts them only when neither raised; a raise from the
    // first skips the second (:456-471).
    let by_ancestry = match reads
        .is_ancestor(owner_id, session_id)
        .await
        .check_deadline()?
    {
        ObserverRead::Unavailable => false,
        owner_first => {
            let session_first = reads
                .is_ancestor(session_id, owner_id)
                .await
                .check_deadline()?;
            !matches!(session_first, ObserverRead::Unavailable)
                && (matches!(owner_first, ObserverRead::Available(true))
                    || matches!(session_first, ObserverRead::Available(true)))
        }
    };
    // A raise from either session read is unrelated (:473-484); a missing row reads as None.
    let current = match reads.session(session_id).await {
        ObserverRead::Available(row) => Some(row),
        ObserverRead::Missing => None,
        ObserverRead::Unavailable => return Ok(false),
        ObserverRead::Deadline => return Err(ReadDeadline),
    };
    let owner_row = match reads.session(owner_id).await {
        ObserverRead::Available(row) => Some(row),
        ObserverRead::Missing => None,
        ObserverRead::Unavailable => return Ok(false),
        ObserverRead::Deadline => return Err(ReadDeadline),
    };
    let session = session_id.to_string();
    let parent = |row: Option<&SessionRow>| row?.parent_session_id.clone();
    let related = by_ancestry
        || parent(current.as_ref()).as_deref() == Some(owner)
        || parent(owner_row.as_ref()).as_deref() == Some(session.as_str());
    Ok(related
        && continuous_terminal(
            terminal_context(current.as_ref()),
            &session,
            terminal_context(owner_row.as_ref()),
            owner,
        ))
}

/// `sessions_have_continuous_terminal_context` (sessions/handoff_identity.py:28-41) with
/// `terminal_contexts_match` (:44-66): either context names the other session, or both name
/// one non-empty terminal id, or one truthy `tty` or `parent_pid`. Values compare as JSON;
/// Python's `1 == 1.0` and `1 == True` are unpinned.
fn continuous_terminal(
    first: Option<Map<String, Value>>,
    first_id: &str,
    second: Option<Map<String, Value>>,
    second_id: &str,
) -> bool {
    let (Some(first), Some(second)) = (first, second) else {
        return false;
    };
    let names = |context: &Map<String, Value>, id: &str| {
        context.get("gobby_session_id").and_then(Value::as_str) == Some(id)
    };
    if names(&second, first_id) || names(&first, second_id) {
        return true;
    }
    let terminal = first
        .get("gobby_terminal_id")
        .and_then(Value::as_str)
        .filter(|terminal| !terminal.is_empty());
    if terminal.is_some() && terminal == second.get("gobby_terminal_id").and_then(Value::as_str) {
        return true;
    }
    ["tty", "parent_pid"].into_iter().any(|field| {
        first
            .get(field)
            .is_some_and(|value| truthy(value) && second.get(field) == Some(value))
    })
}

/// `parse_terminal_context_value` (terminal_context.py:17-31): a non-empty object, stored as
/// one or as its JSON text.
fn terminal_context(row: Option<&SessionRow>) -> Option<Map<String, Value>> {
    let context = match row?.terminal_context.as_ref()? {
        Value::Object(context) => context.clone(),
        Value::String(text) => match serde_json::from_str(text) {
            Ok(Value::Object(context)) => context,
            _ => return None,
        },
        _ => return None,
    };
    (!context.is_empty()).then_some(context)
}

/// `f"#{task.seq_num}" if task.seq_num else task.id[:8]` (:375).
fn task_ref(task: &TaskRow) -> String {
    match task.seq_num {
        Some(seq_num) if seq_num != 0 => format!("#{seq_num}"),
        _ => task.id.chars().take(8).collect(),
    }
}

/// Python's `datetime.isoformat()` of a UTC time: microseconds only when non-zero.
pub(super) fn isoformat_utc(at: OffsetDateTime) -> String {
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

/// The time a held arm names (found_work_gate.py:55-68), with its own offset or UTC if no
/// offset was supplied. Returns `None` for an invalid time. Reads `YYYY-MM-DD` followed by
/// `T` or a space and `HH:MM:SS`, an optional fraction, and an optional `±HH:MM` offset,
/// with `Z` equivalent to `+00:00`. Drops fractional digits past the sixth.
/// Other shapes accepted by `datetime.fromisoformat` are unpinned.
pub(in crate::engine) fn arm_time(value: &Value) -> Option<OffsetDateTime> {
    let text = value.as_str()?.replace('Z', "+00:00");
    let bytes = text.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = digits(&bytes[0..4])?;
    let month = digits(&bytes[5..7])?;
    let day = digits(&bytes[8..10])?;
    let hour = digits(&bytes[11..13])?;
    let minute = digits(&bytes[14..16])?;
    let second = digits(&bytes[17..19])?;
    if year == 0 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let month = Month::try_from(u8::try_from(month).ok()?).ok()?;
    let date = Date::from_calendar_date(i32::from(year), month, u8::try_from(day).ok()?).ok()?;

    let mut rest = &bytes[19..];
    let mut microsecond = 0;
    if let Some(fraction) = rest.strip_prefix(b".") {
        let width = fraction
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if width == 0 {
            return None;
        }
        let kept = width.min(6);
        for byte in &fraction[..kept] {
            microsecond = microsecond * 10 + u32::from(byte - b'0');
        }
        for _ in kept..6 {
            microsecond *= 10;
        }
        rest = &fraction[width..];
    }
    let offset = match rest {
        [] => UtcOffset::UTC,
        [sign @ (b'+' | b'-'), h0, h1, b':', m0, m1] => {
            let hours = i8::try_from(digits(&[*h0, *h1])?).ok()?;
            let minutes = i8::try_from(digits(&[*m0, *m1])?).ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let sign = if *sign == b'-' { -1 } else { 1 };
            UtcOffset::from_hms(sign * hours, sign * minutes, 0).ok()?
        }
        _ => return None,
    };
    let time = Time::from_hms_micro(
        u8::try_from(hour).ok()?,
        u8::try_from(minute).ok()?,
        u8::try_from(second).ok()?,
        microsecond,
    )
    .ok()?;
    Some(date.with_time(time).assume_offset(offset))
}

/// ASCII digits as a number; `None` on any other byte. Callers pass at most four digits.
fn digits(bytes: &[u8]) -> Option<u16> {
    bytes.iter().try_fold(0_u16, |number, byte| {
        byte.is_ascii_digit()
            .then(|| number * 10 + u16::from(byte - b'0'))
    })
}
