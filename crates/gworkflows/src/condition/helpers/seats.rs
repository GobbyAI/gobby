//! Session identity, composer and readiness helpers (`condition_helpers_sessions.py:42-87`,
//! `engine/idle_declaration.py:118-132`, `engine/seat_messages.py:11-46`).

use super::sessions::{HelperQueries, Reads};
use crate::condition::HelperError;
use crate::condition::regex_specs::{
    MatchMode, NativeCompiler, PatternCompiler, RegexSpec, fullmatches_any,
};
use crate::condition::value::{Value, truthy};

/// The ledger states `read_composer` reports.
const COMPOSER_STATES: [&str; 4] = ["empty", "draft", "held", "unknown"];

/// The first line of a readiness send (`idle_declaration.py:128`).
const READINESS: &str = r"(?:LANE=\S* )?EVENT=SEAT_READY (?:RUN=\S+ )?NOTE=idle";

fn nonempty(value: &Value) -> Option<&str> {
    match value {
        Value::Str(text) if !text.is_empty() => Some(text),
        _ => None,
    }
}

/// `session_refs_equal(caller_ref, left_ref, right_ref)`: both refs resolve in the caller's
/// project to the same session. Anything unresolvable is false.
pub async fn session_refs_equal(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
    left: &Value,
    right: &Value,
) -> Result<bool, HelperError> {
    let (Some(caller), Some(left), Some(right)) =
        (nonempty(caller), nonempty(left), nonempty(right))
    else {
        return Ok(false);
    };
    let Some(caller) = reads.session(caller, None).await? else {
        return Ok(false);
    };
    let project = caller.project_id.as_deref();
    let Some(left) = reads.session(left, project).await? else {
        return Ok(false);
    };
    let Some(right) = reads.session(right, project).await? else {
        return Ok(false);
    };
    Ok(left.id == right.id)
}

/// `session_composer_state(caller_ref, target_ref)`: the ledger's state for the target's live
/// terminal, `"none"` when the caller, the target or its terminal is missing. A state outside
/// the ledger's four is an error.
pub async fn session_composer_state(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
    target: &Value,
) -> Result<String, HelperError> {
    let none = || Ok("none".to_owned());
    let (Some(caller), Some(target)) = (nonempty(caller), nonempty(target)) else {
        return none();
    };
    let Some(caller) = reads.session(caller, None).await? else {
        return none();
    };
    let project = caller.project_id.as_deref();
    let Some(target) = reads.queries().named_session(target, project).await? else {
        return none();
    };
    let Some(terminal) = reads.queries().live_terminal(&target.id).await? else {
        return none();
    };
    let state = reads.queries().composer(&terminal).await?;
    if COMPOSER_STATES.contains(&state.as_str()) {
        Ok(state)
    } else {
        Err(HelperError::Exception)
    }
}

/// `seat_readiness_completed(caller_id, output)`: whether a send this tool call persisted from
/// the caller to another session opens with a readiness line.
pub async fn seat_readiness_completed(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
    output: &Value,
) -> Result<bool, HelperError> {
    if !truthy(caller) {
        return Ok(false);
    }
    let mut lines = Vec::new();
    for id in message_ids(output)? {
        let Some(message) = reads.queries().message(&id).await? else {
            continue;
        };
        let from_caller = matches!(caller, Value::Str(caller) if **caller == *message.from_session);
        if message.from_session != message.to_session && from_caller {
            let first = message
                .content
                .split_once('\n')
                .map_or(message.content.as_str(), |(first, _)| first);
            lines.push(first.to_owned());
        }
    }
    if lines.is_empty() {
        return Ok(false);
    }
    let spec = RegexSpec {
        field: String::new(),
        pattern: READINESS.to_owned(),
        mode: MatchMode::FullMatch,
        ignore_case: false,
    };
    let mut compiler = NativeCompiler;
    let compiled = compiler
        .compile(&spec)
        .map_err(|_| HelperError::Exception)?;
    fullmatches_any(&mut compiler, &compiled, lines.iter().map(String::as_str))
        .map_err(|_| HelperError::Exception)
}

/// `result_body(output).get("message_ids")`, keeping its string items.
fn message_ids(output: &Value) -> Result<Vec<String>, HelperError> {
    let Value::Dict(output) = output else {
        return Ok(Vec::new());
    };
    let key = |name: &str| Value::Str(name.into());
    let get = |dict: &crate::condition::value::Dict, name: &str| {
        dict.get(&key(name))
            .map(|found| found.cloned())
            .map_err(|_| HelperError::Exception)
    };
    let body = match get(output, "result")? {
        Some(Value::Dict(body)) => body,
        _ => output.clone(),
    };
    Ok(match get(&body, "message_ids")? {
        Some(Value::List(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::Str(id) => Some(id.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}
