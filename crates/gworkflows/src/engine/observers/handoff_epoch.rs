//! The handoff epoch state the context observer keeps (workflows/observer_context_usage.py:
//! 244-354): the recorded handoff tool outcome, its gate, and the epoch reset.

use gobby_core::tool_outcomes::hook_event_tool_outcome;
use serde_json::{Map, Value, json};

use super::context::{
    BLOCK_MESSAGE_VARIABLE, PRESSURE_BAND_VARIABLE, TOOL_CALLS_SINCE_NUDGE_VARIABLE,
    UNKNOWN_ANNOUNCED_VARIABLE,
};
use super::values::Scratch;
use crate::event::HookEvent;
use crate::normalize::segments::truthy;
use uuid::Uuid;

// sessions/handoff.py:35-37.
pub(super) const HANDOFF_RESULT_VARIABLE: &str = "context_compact_handoff_result";
pub(super) const HANDOFF_UNAVAILABLE_VARIABLE: &str = "context_compact_handoff_unavailable";
const HANDOFF_DELIVERY_FAILURES_VARIABLE: &str = "context_compact_handoff_delivery_failures";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Gate {
    Pending,
    Failed,
}

fn is_true(map: &Map<String, Value>, key: &str) -> bool {
    matches!(map.get(key), Some(Value::Bool(true)))
}

fn non_empty_text(map: &Map<String, Value>, key: &str) -> Value {
    match map.get(key) {
        Some(Value::String(text)) if !text.is_empty() => Value::String(text.clone()),
        _ => Value::Null,
    }
}

/// `_handoff_gate` (:312-324).
pub(super) fn handoff_gate(scratch: &Scratch<'_>) -> Option<Gate> {
    let result = scratch.get(HANDOFF_RESULT_VARIABLE)?.as_object()?;
    if is_true(result, "compacted")
        || is_true(result, "attempt_pending")
        || is_true(result, "delivery_pending")
    {
        return Some(Gate::Pending);
    }
    if matches!(result.get("compacted"), Some(Value::Bool(false)))
        || is_true(result, "delivery_failed")
    {
        return Some(Gate::Failed);
    }
    None
}

/// `_reset_epoch_state` (:347-354).
pub(super) fn reset_epoch_state(scratch: &mut Scratch<'_>) {
    scratch.set(PRESSURE_BAND_VARIABLE, "none");
    scratch.set(TOOL_CALLS_SINCE_NUDGE_VARIABLE, 0);
    scratch.set(BLOCK_MESSAGE_VARIABLE, "");
    scratch.set(HANDOFF_UNAVAILABLE_VARIABLE, false);
    scratch.set(HANDOFF_DELIVERY_FAILURES_VARIABLE, 0);
    scratch.set(UNKNOWN_ANNOUNCED_VARIABLE, false);
    scratch.set(HANDOFF_RESULT_VARIABLE, Value::Null);
}

/// `_record_handoff_result` (:244-309).
///
/// Python reads the set-handoff outcome with `tool_outcome_from_data(data)` (:265), after the
/// shell-commit observer earlier in the same dispatch normalized it into `data`
/// (observer_utils.py:76-89, observer_dispatch.py:158). The event is immutable here, so the
/// same normalization is computed without the write.
///
/// The staged-delivery record (:268-290) binds only when the payload names the verified driver
/// session. Python compares it with `metadata._platform_session_id` (:274); that metadata is
/// unverified, so it is never read here (ruling S2).
pub(super) fn record_handoff_result(
    event: &HookEvent,
    session_id: Uuid,
    scratch: &mut Scratch<'_>,
) {
    let data = &event.data;
    if data.get("mcp_server").and_then(Value::as_str) != Some("gobby-sessions") {
        return;
    }
    let mut payload = data.get("tool_output");
    if let Some(envelope) = payload.and_then(Value::as_object)
        && let Some(result) = envelope.get("result").filter(|result| result.is_object())
    {
        if !is_true(envelope, "success") {
            return;
        }
        payload = Some(result);
    }
    let Some(payload) = payload.and_then(Value::as_object) else {
        return;
    };

    let tool = data.get("mcp_tool").and_then(Value::as_str);
    if tool == Some("get_handoff") {
        if is_true(payload, "found") {
            reset_epoch_state(scratch);
        }
        return;
    }
    if tool != Some("set_handoff") {
        return;
    }
    let outcome = hook_event_tool_outcome(
        &Value::Object(data.clone()),
        &Value::Object(event.metadata.clone()),
    );
    if outcome.succeeded() != Some(true) {
        return;
    }

    let attempt_id = payload
        .get("attempt_id")
        .and_then(Value::as_str)
        .filter(|attempt| !attempt.is_empty());
    let verified_session = session_id.to_string();
    if let Some(attempt_id) = attempt_id.filter(|_| {
        is_true(payload, "handoff_staged")
            && is_true(payload, "delivery_pending")
            && payload.get("session_id").and_then(Value::as_str) == Some(verified_session.as_str())
            && payload.get("clear_session").is_some_and(Value::is_boolean)
    }) {
        let previous = scratch
            .get(HANDOFF_RESULT_VARIABLE)
            .and_then(Value::as_object);
        if previous.is_some_and(|previous| {
            is_true(previous, "delivery_failed")
                && previous.get("attempt_id").and_then(Value::as_str) == Some(attempt_id)
        }) {
            return;
        }
        let clear_session = payload.get("clear_session").cloned().unwrap_or(Value::Null);
        scratch.set(
            HANDOFF_RESULT_VARIABLE,
            json!({
                "handoff_staged": true,
                "delivery_pending": true,
                "attempt_id": attempt_id,
                "clear_session": clear_session,
            }),
        );
        return;
    }

    if let Some(compacted) = payload.get("compacted").and_then(Value::as_bool) {
        scratch.set(
            HANDOFF_RESULT_VARIABLE,
            json!({
                "compacted": compacted,
                "reason": non_empty_text(payload, "reason"),
                "error_code": non_empty_text(payload, "error_code"),
            }),
        );
        return;
    }

    if clear_session_requested(data) && clear_attempt_is_pending(payload) {
        // `payload.get("reason") or payload.get("error")`, kept only as a non-empty string.
        let reason = match payload.get("reason") {
            Some(reason) if truthy(reason) => reason,
            _ => payload.get("error").unwrap_or(&Value::Null),
        };
        let reason = match reason {
            Value::String(text) if !text.is_empty() => Value::String(text.clone()),
            _ => Value::Null,
        };
        scratch.set(
            HANDOFF_RESULT_VARIABLE,
            json!({"compacted": null, "reason": reason, "attempt_pending": true}),
        );
    }
}

/// `_clear_session_requested` (:327-333).
fn clear_session_requested(data: &Map<String, Value>) -> bool {
    let Some(raw_input) = data.get("tool_input").and_then(Value::as_object) else {
        return false;
    };
    let arguments = raw_input
        .get("arguments")
        .and_then(Value::as_object)
        .unwrap_or(raw_input);
    is_true(arguments, "clear_session")
}

/// `_clear_attempt_is_pending` (:336-344).
fn clear_attempt_is_pending(payload: &Map<String, Value>) -> bool {
    if is_true(payload, "attempt_pending") {
        return true;
    }
    if !is_true(payload, "success") && !is_true(payload, "queued") {
        return false;
    }
    ["handoff_staged", "command_sent", "queued", "cleared"]
        .iter()
        .any(|field| is_true(payload, field))
}
