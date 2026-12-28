//! The CLI process that a session's recorded terminal context names.

use gobby_core::process_identity::recorded_process_is_alive;
use serde_json::{Map, Value};

use crate::http::truthy;

/// Python's `terminal_process_contexts_match`.
pub(crate) fn same_process(first: &Map<String, Value>, second: &Map<String, Value>) -> bool {
    let same_terminal = ["gobby_terminal_id", "tty", "parent_pid"]
        .into_iter()
        .any(|field| truthy(first.get(field)) && first.get(field) == second.get(field));
    let same_number = |field: &str| {
        let number = first.get(field).and_then(number_or_text);
        number.is_some_and(|number| number > 0.0)
            && number == second.get(field).and_then(number_or_text)
    };
    same_terminal && same_number("parent_pid") && same_number("parent_create_time")
}

/// Whether the CLI process that the context names still runs. A context without a full
/// process identity proves nothing.
pub(crate) fn recorded_process_runs(context: &Map<String, Value>) -> Option<bool> {
    let pid = match context.get("parent_pid") {
        Some(Value::Number(pid)) => pid.as_u64(),
        Some(Value::String(pid)) if pid.bytes().all(|byte| byte.is_ascii_digit()) => {
            pid.parse().ok()
        }
        _ => None,
    };
    let started = context
        .get("parent_create_time")
        .and_then(number_or_text)
        .filter(|started| started.is_finite() && *started > 0.0);
    let (pid, started) = (pid.filter(|&pid| pid > 0)?, started?);
    Some(u32::try_from(pid).is_ok_and(|pid| recorded_process_is_alive(pid, started)))
}

/// A recorded number, or a string holding one.
fn number_or_text(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}
