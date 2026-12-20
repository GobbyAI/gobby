//! A session variable holding the last counted tool call ids, so a replayed hook delivery
//! counts once. The window is bounded: a replay older than the window counts again.

use serde_json::{Map, Value};

/// How many counted call ids a session remembers per variable.
pub const COUNTED_CALL_WINDOW: usize = 64;

/// Whether `call` is among the ids stored under `key`.
pub fn already_counted(variables: &Map<String, Value>, key: &str, call: &str) -> bool {
    stored(variables, key).any(|id| id == call)
}

/// Append `call` under `key`, keeping only the newest [`COUNTED_CALL_WINDOW`] ids.
pub fn remember_counted(variables: &mut Map<String, Value>, key: &str, call: &str) {
    let mut calls: Vec<Value> = stored(variables, key).map(Value::from).collect();
    calls.push(call.into());
    calls.drain(..calls.len().saturating_sub(COUNTED_CALL_WINDOW));
    variables.insert(key.to_owned(), Value::Array(calls));
}

fn stored<'a>(variables: &'a Map<String, Value>, key: &str) -> impl Iterator<Item = &'a str> {
    variables
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}
