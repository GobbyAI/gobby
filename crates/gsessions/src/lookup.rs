//! Current-session and active-terminal lookup, ported from Python's
//! `find_by_external_id` and `find_active_by_terminal_context`.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::{SessionRow, terminal_context};
use crate::store::SELECT_SESSIONS;

/// Python's `MAX_TERMINAL_SESSION_CANDIDATES`: the most recently updated active
/// rows a terminal lookup scores.
const TERMINAL_CANDIDATES: i64 = 250;

/// The context fields a terminal lookup compares when both sides set them.
const TERMINAL_FIELDS: [&str; 3] = ["tty", "term_session_id", "gobby_terminal_id"];

#[derive(Debug, thiserror::Error)]
pub enum LookupError {
    #[error("multiple sessions share the canonical identity")]
    AmbiguousCurrent,
    #[error("parent_pid must be a positive integer")]
    InvalidParentPid,
    #[error(transparent)]
    Storage(#[from] TransactionError),
}

/// The terminal session with this canonical provider identity. Two rows sharing
/// it are an error, never a silent choice.
pub async fn find_current(
    tx: &Transaction<'_>,
    external_id: &str,
    project_id: Uuid,
    source: &str,
) -> Result<Option<SessionRow>, LookupError> {
    let statement = format!(
        "{SELECT_SESSIONS} WHERE s.external_id = $1 AND s.project_id = $2 AND s.source = $3
         AND s.session_type = 'terminal' ORDER BY s.created_at, s.id LIMIT 2"
    );
    let mut rows: Vec<SessionRow> = tx
        .query_as(&statement, &[&external_id, &project_id, &source])
        .await?;
    match rows.len() {
        0 => Ok(None),
        1 => Ok(rows.pop()),
        _ => Err(LookupError::AmbiguousCurrent),
    }
}

/// The unique best-scoring active session of `project_id` whose terminal
/// identity matches. A matching parent PID scores 100 and each matching
/// context field 1; any conflicting field excludes a row, and a tie for the
/// best score resolves to none. `parent_pid` must be a positive JSON integer.
pub async fn find_by_terminal_context(
    tx: &Transaction<'_>,
    project_id: Uuid,
    parent_pid: &Value,
    context: Option<&Map<String, Value>>,
) -> Result<Option<SessionRow>, LookupError> {
    let parent_pid = match parent_pid {
        Value::Number(number) => number.as_u64().filter(|&pid| pid > 0),
        _ => None,
    }
    .ok_or(LookupError::InvalidParentPid)?;
    let statement = format!(
        "{SELECT_SESSIONS} WHERE s.project_id = $1 AND s.status = 'active'
         AND s.terminal_context IS NOT NULL ORDER BY s.updated_at DESC LIMIT $2"
    );
    let rows: Vec<SessionRow> = tx
        .query_as(&statement, &[&project_id, &TERMINAL_CANDIDATES])
        .await?;
    let empty = Map::new();
    let requested = context.unwrap_or(&empty);
    let mut best: Option<(u64, Option<SessionRow>)> = None;
    for row in rows {
        let stored = terminal_context(row.terminal_context.as_ref());
        let stored = stored.as_ref().and_then(Value::as_object).unwrap_or(&empty);
        let Some(score) = match_score(requested, stored, parent_pid) else {
            continue;
        };
        match &mut best {
            Some((top, _)) if score < *top => {}
            Some((top, winner)) if score == *top => *winner = None,
            _ => best = Some((score, Some(row))),
        }
    }
    Ok(best.and_then(|(_, winner)| winner))
}

/// Python's `terminal_session_match_score`.
fn match_score(
    requested: &Map<String, Value>,
    stored: &Map<String, Value>,
    parent_pid: u64,
) -> Option<u64> {
    let pid_match = stored_parent_pid(stored.get("parent_pid")) == Some(parent_pid);
    let mut score = 0;
    for field in TERMINAL_FIELDS {
        let (Some(asked), Some(held)) = (text(requested, field), text(stored, field)) else {
            continue;
        };
        if asked != held {
            return None;
        }
        score += 1;
    }
    match (pid_match, score) {
        (true, _) => Some(score + 100),
        (false, 0) => None,
        (false, _) => Some(score),
    }
}

/// A context field's value when it is a non-empty string.
fn text<'a>(context: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
    context
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// Python's `normalize_context_parent_pid` for a stored value: a positive
/// integer, or a string of ASCII digits naming one.
fn stored_parent_pid(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => {
            text.parse().ok()
        }
        _ => None,
    }
    .filter(|&pid| pid > 0)
}
