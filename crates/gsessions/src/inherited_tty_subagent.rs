//! Counts a native subagent bound through an inherited parent TTY (Python
//! `_ensure_bound_grok_native_subagent`, `hooks/event_handlers/_agent.py:110`).
//!
//! The caller keeps the provider-source and native-binding gates; this owner takes the session.

use gobby_core::admission::py_strip;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::session_ref::py_int;
use gobby_core::session_variables::mutate_in;
use serde_json::{Map, Value};
use uuid::Uuid;

const COUNT: &str = "subagent_count";
const FLAG: &str = "is_subagent";

/// What counting the inherited subagent did to the session's stored variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InheritedTtyCount {
    /// A native subagent was already in flight; nothing was written.
    AlreadyActive,
    /// The counter was adjusted and the flag derived from it.
    Counted {
        subagent_count: i64,
        is_subagent: bool,
    },
}

/// Count one inherited-TTY subagent on `session_id` unless one is already active.
///
/// Python checks (`session_has_active_native_subagent`) and adjusts
/// (`adjust_counter_and_derive_boolean`) in two transactions; both run here on one
/// locked projection of the stored variables, without defaults.
pub async fn count_inherited_tty_subagent(
    pool: &Pool,
    session_id: Uuid,
    _call_id: Option<&str>,
) -> Result<InheritedTtyCount, DomainError> {
    pool.transaction(None, async |txn| {
        mutate_in(txn, session_id, &[COUNT, FLAG], false, count).await
    })
    .await
    .map_err(DomainError::internal)
}

fn count(variables: &mut Map<String, Value>) -> (InheritedTtyCount, bool) {
    let flag = variables.get(FLAG).is_some_and(truthy);
    if flag || variables.get(COUNT).is_some_and(positive_int) {
        return (InheritedTtyCount::AlreadyActive, false);
    }
    // Only a stored JSON integer counts; anything else restarts from zero.
    let stored = variables.get(COUNT).and_then(Value::as_i64).unwrap_or(0);
    let subagent_count = stored.saturating_add(1).max(0);
    let is_subagent = subagent_count > 0;
    variables.insert(COUNT.to_owned(), Value::from(subagent_count));
    variables.insert(FLAG.to_owned(), Value::Bool(is_subagent));
    (
        InheritedTtyCount::Counted {
            subagent_count,
            is_subagent,
        },
        true,
    )
}

/// Python truthiness of a decoded JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Whether Python `int(value or 0) > 0` holds; an uncoercible value counts as zero.
fn positive_int(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => match number.as_i64() {
            Some(int) => int > 0,
            None => number.as_u64().is_some() || number.as_f64().is_some_and(|n| n >= 1.0),
        },
        Value::String(text) => positive_int_literal(text),
        Value::Null | Value::Array(_) | Value::Object(_) => false,
    }
}

/// Python `int(text) > 0` for a base-10 literal: surrounding whitespace, one sign, and
/// single underscores between digits.
fn positive_int_literal(text: &str) -> bool {
    let body = py_strip(text);
    let (negative, digits) = match body.as_bytes().first() {
        Some(b'-') => (true, &body[1..]),
        Some(b'+') => (false, &body[1..]),
        _ => (false, body),
    };
    if digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return false;
    }
    py_int(&digits.replace('_', "")).is_ok_and(|normalized| !negative && normalized != "0")
}
