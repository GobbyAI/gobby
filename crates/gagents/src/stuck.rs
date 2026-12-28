//! The stuck detector's verdicts: the tool loop (`src/gobby/autonomous/stuck_detector.py:277-396`),
//! pure over a session's recent progress events, and the task loop (`:169-228`), read from the
//! session's task selections.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::progress::{ProgressEvent, ProgressKind, is_stagnant, recent_events};
use serde_json::Value;
use uuid::Uuid;

use crate::parked::{awaits_completion, has_active_agent_wait};

/// A run without a progress event for longer is stagnant.
pub(crate) const STAGNATION_THRESHOLD: TimeDelta = TimeDelta::seconds(600);
const TASK_LOOP_THRESHOLD: u32 = 3;
const TASK_WINDOW: u32 = 10;
const TOOL_LOOP_THRESHOLD: u32 = 5;
const TOOL_WINDOW: u32 = 20;

/// What a stuck session is stuck in.
#[derive(Debug, Clone, PartialEq)]
pub enum Stuck {
    TaskLoop(TaskLoop),
    /// No progress for `seconds` of the host's awake time.
    Stagnation {
        seconds: f64,
    },
    ToolLoop(ToolLoop),
}

/// The first finding over the session's stored state, in Python's order: the task loop, the
/// progress stagnation, the tool loop (`StuckDetector.is_stuck`,
/// `src/gobby/autonomous/stuck_detector.py:398-431`).
///
/// `awake` answers the seconds the host was awake since an instant.
///
/// # Errors
///
/// A read failed.
pub async fn find_stuck(
    pool: &Pool,
    session_id: Uuid,
    run_since: DateTime<Utc>,
    now: DateTime<Utc>,
    awake: impl Fn(DateTime<Utc>) -> f64,
) -> Result<Option<Stuck>, DomainError> {
    let task_loop = pool
        .read_snapshot(async |tx| {
            task_loop(tx, session_id, now.into(), TASK_WINDOW, TASK_LOOP_THRESHOLD).await
        })
        .await
        .map_err(DomainError::internal)?;
    if let Some(found) = task_loop {
        return Ok(Some(Stuck::TaskLoop(found)));
    }
    let events = recent_events(pool, session_id, TOOL_WINDOW).await?;
    let last = events.first();
    if is_stagnant(
        last,
        Some(run_since),
        STAGNATION_THRESHOLD.as_seconds_f64(),
        &awake,
    ) {
        let baseline = last.map_or(run_since, |event| event.recorded_at.max(run_since));
        return Ok(Some(Stuck::Stagnation {
            seconds: awake(baseline),
        }));
    }
    Ok(tool_loop(&events, TOOL_LOOP_THRESHOLD).map(Stuck::ToolLoop))
}

/// Whether `stuck` is quiet because the session waits (`LifecycleMonitor._parked_on_completion`,
/// `src/gobby/agents/lifecycle_monitor.py:705-721`): stagnation for any completion, a passive
/// tool loop for an agent run. A failed read counts as not waiting.
pub async fn is_quiet(pool: &Pool, session_id: Uuid, stuck: &Stuck, now: DateTime<Utc>) -> bool {
    let waits = match stuck {
        Stuck::Stagnation { .. } => awaits_completion(pool, session_id, now).await,
        Stuck::ToolLoop(found) if found.passive_wait => {
            has_active_agent_wait(pool, session_id).await
        }
        Stuck::ToolLoop(_) | Stuck::TaskLoop(_) => return false,
    };
    waits.unwrap_or_else(|error| {
        tracing::warn!(
            %session_id,
            error_class = error.log_class(),
            "Could not read a session's completion waits"
        );
        false
    })
}

/// A task-loop finding: the details `StuckDetector.detect_task_loop` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLoop {
    pub task_id: Uuid,
    pub selection_count: u32,
    pub threshold: u32,
}

/// Selections an hour or older are out of the window.
const SELECTION_HORIZON: Duration = Duration::from_secs(60 * 60);

/// The task loop among `session_id`'s last `window` task selections made after an hour
/// before `now`, at `threshold` selections of one task; none when no task reaches it.
///
/// The most selected task is the loop. Equal counts go to the lowest task id, and equal
/// selection times to the later stored row; Python leaves both orders undefined.
pub async fn task_loop(
    tx: &Transaction<'_>,
    session_id: Uuid,
    now: SystemTime,
    window: u32,
    threshold: u32,
) -> Result<Option<TaskLoop>, TransactionError> {
    let cutoff = now - SELECTION_HORIZON;
    let row = tx
        .query_opt(
            "SELECT task_id, count(*) AS selections
             FROM (SELECT task_id FROM task_selection_history
                   WHERE session_id = $1 AND selected_at > $2
                   ORDER BY selected_at DESC, id DESC
                   LIMIT $3) recent
             GROUP BY task_id
             HAVING count(*) >= $4
             ORDER BY count(*) DESC, task_id
             LIMIT 1",
            &[
                &session_id,
                &cutoff,
                &i64::from(window),
                &i64::from(threshold),
            ],
        )
        .await?;
    Ok(row.map(|row| TaskLoop {
        task_id: row.get("task_id"),
        selection_count: u32::try_from(row.get::<_, i64>("selections")).unwrap_or(u32::MAX),
        threshold,
    }))
}

/// A tool-loop finding: the details `StuckDetector.detect_tool_loop` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLoop {
    /// The repeated pattern: the tool name for a passive wait, else
    /// `<tool>:<sorted arg keys>:<arg fingerprint>`.
    pub tool_pattern: String,
    pub call_count: u32,
    pub threshold: u32,
    /// A run of passive waits, which the parked check reads (`crate::parked`).
    pub passive_wait: bool,
}

/// The tool loop among `events`, newest first as `gobby_sessions::progress::recent_events`
/// returns them, at `threshold` repeats; none when no pattern reaches it.
///
/// A streak of passive waits at the newest end counts its completions. Otherwise each call
/// counts once: a completion pairs with a pending start of the same pattern, and an unpaired
/// start or completion counts alone. Of the patterns whose count reaches `threshold`, the
/// first inserted, oldest first, is the loop. The string arg keys print as Python's list
/// repr, except for the non-ASCII escapes `python_repr` leaves out.
pub fn tool_loop(events: &[ProgressEvent], threshold: u32) -> Option<ToolLoop> {
    if events.is_empty() {
        return None;
    }
    let mut passive_tool = "wait".to_owned();
    let mut passive_waits = 0;
    for event in events.iter().take_while(|event| passive(event)) {
        if let Some(name) = effective_name(event) {
            passive_tool = name.to_owned();
        }
        if event.kind != ProgressKind::ToolStarted {
            passive_waits += 1;
        }
    }
    if passive_waits >= threshold {
        return Some(ToolLoop {
            tool_pattern: passive_tool,
            call_count: passive_waits,
            threshold,
            passive_wait: true,
        });
    }
    let mut counts: Vec<(String, u32)> = Vec::new();
    let mut pending: Vec<(String, u32)> = Vec::new();
    for event in events.iter().rev() {
        if event.tool_name.as_deref().is_none_or(str::is_empty) || passive(event) {
            continue;
        }
        let Some(name) = effective_name(event) else {
            continue;
        };
        let key = pattern(name, &event.details);
        if event.kind == ProgressKind::ToolStarted {
            *slot(&mut pending, &key) += 1;
        } else if let Some(open) = pending.iter_mut().find(|(open, _)| *open == key)
            && open.1 > 0
        {
            open.1 -= 1;
            continue;
        }
        *slot(&mut counts, &key) += 1;
    }
    counts
        .into_iter()
        .find(|(_, count)| *count >= threshold)
        .map(|(tool_pattern, call_count)| ToolLoop {
            tool_pattern,
            call_count,
            threshold,
            passive_wait: false,
        })
}

fn passive(event: &ProgressEvent) -> bool {
    event.details["is_passive_wait"] == Value::Bool(true)
}

/// The details' non-empty `effective_tool_name`, else the event's non-empty tool name.
fn effective_name(event: &ProgressEvent) -> Option<&str> {
    let named = |name: &&str| !name.is_empty();
    event.details["effective_tool_name"]
        .as_str()
        .filter(named)
        .or(event.tool_name.as_deref().filter(named))
}

fn pattern(name: &str, details: &Value) -> String {
    let mut keys: Vec<String> = match &details["tool_args_keys"] {
        Value::Array(keys) => keys.iter().map(python_str).collect(),
        _ => Vec::new(),
    };
    keys.sort();
    let keys: Vec<String> = keys.iter().map(|key| python_repr(key)).collect();
    let fingerprint = details
        .get("tool_args_fingerprint")
        .map_or_else(|| "<missing>".to_owned(), python_str);
    format!("{name}:[{}]:{fingerprint}", keys.join(", "))
}

/// Python's `str(value)` for the JSON scalars a detail holds.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string(),
    }
}

/// Python's `repr(text)`: single quotes unless the text holds a single quote and no double
/// quote; the quote, backslash, `\t`, `\n` and `\r` escaped; other control characters as
/// `\xNN`. Printable non-ASCII characters stay as they are; Python's escape of a non-ASCII
/// space or format character (for one, U+00A0) is not reproduced.
fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => {
                let _ = write!(out, "\\x{:02x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn slot<'a>(entries: &'a mut Vec<(String, u32)>, key: &str) -> &'a mut u32 {
    let at = match entries.iter().position(|(entry, _)| entry == key) {
        Some(at) => at,
        None => {
            entries.push((key.to_owned(), 0));
            entries.len() - 1
        }
    };
    &mut entries[at].1
}
