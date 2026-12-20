//! Shared Codex lifecycle annotation.

use gobby_workflows::event::{
    HookEvent, HookEventType, TurnDisposition, WaitKind, WaitResolution, correlate_hook_lifecycle,
};
use serde_json::{Map, Value};

fn has_wait_token(event: &HookEvent) -> bool {
    event
        .lifecycle
        .wait_token
        .as_ref()
        .is_some_and(|token| !token.is_empty())
}

/// Annotate a normalized Codex hook event.
pub(super) fn annotate_codex_hook_event(event: &mut HookEvent, hook_type: &str) {
    correlate_hook_lifecycle(event);
    match hook_type {
        "Stop" => event.lifecycle.turn_disposition = TurnDisposition::Completed,
        "Interrupt" => event.lifecycle.turn_disposition = TurnDisposition::UserInterrupted,
        "PermissionRequest" if has_wait_token(event) => {
            event.lifecycle.wait_kind = Some(WaitKind::Approval);
        }
        _ => {}
    }
}

fn is_input_request(method: &str) -> bool {
    matches!(
        method,
        "item/tool/requestUserInput"
            | "item/requestUserInput"
            | "turn/requestUserInput"
            | "mcpServer/elicitation/request"
    )
}

fn is_approval_request(method: &str) -> bool {
    method.ends_with("/requestApproval")
}

/// The JSON-RPC id a request waits under and its `serverRequest/resolved` names, as text. A
/// request's id comes only from the transport's key: its own `requestId` is provider content.
fn rpc_wait_token(method: &str, params: &Map<String, Value>) -> Option<String> {
    let key = if method == "serverRequest/resolved" {
        "requestId"
    } else if is_input_request(method) || is_approval_request(method) {
        "_gobby_request_id"
    } else {
        return None;
    };
    match params.get(key)? {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        Value::Number(id) if id.is_i64() || id.is_u64() => Some(id.to_string()),
        _ => None,
    }
}

/// Annotate a normalized Codex app-server event with provider lifecycle evidence.
pub fn annotate_codex_app_event(event: &mut HookEvent, method: &str, params: &Map<String, Value>) {
    correlate_hook_lifecycle(event);
    if let Some(token) = rpc_wait_token(method, params) {
        event.lifecycle.wait_token = Some(token);
    }
    match method {
        "turn/completed" => {
            let status = match params.get("turn").and_then(Value::as_object) {
                Some(turn) => turn.get("status"),
                None => params.get("status"),
            }
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase();
            event.lifecycle.turn_disposition = match status.as_str() {
                "interrupted" => {
                    event.event_type = HookEventType::Interrupt;
                    TurnDisposition::UserInterrupted
                }
                "failed" | "cancelled" | "canceled" => TurnDisposition::EndedNonUser,
                _ => TurnDisposition::Completed,
            };
        }
        method if is_input_request(method) && has_wait_token(event) => {
            event.lifecycle.wait_kind = Some(WaitKind::Input);
        }
        method if is_approval_request(method) && has_wait_token(event) => {
            event.lifecycle.wait_kind = Some(WaitKind::Approval);
        }
        "serverRequest/resolved" if has_wait_token(event) => {
            event.lifecycle.wait_resolution = Some(WaitResolution::Ambiguous);
        }
        "thread/status/changed" => annotate_thread_status(event, params),
        _ => {}
    }
}

fn annotate_thread_status(event: &mut HookEvent, params: &Map<String, Value>) {
    let mut flags = Vec::new();
    match params.get("status") {
        Some(Value::String(status)) => flags.push(status.as_str()),
        Some(Value::Object(status)) => {
            flags.extend(status.get("type").and_then(Value::as_str));
            for key in ["activeFlags", "active_flags", "flags"] {
                if let Some(values) = status.get(key).and_then(Value::as_array) {
                    flags.extend(values.iter().filter_map(Value::as_str));
                }
            }
        }
        _ => {}
    }
    let normalized: Vec<_> = flags
        .into_iter()
        .map(|flag| flag.replace('-', "_").to_lowercase())
        .collect();
    let contains = |choices: &[&str]| {
        normalized
            .iter()
            .any(|flag| choices.contains(&flag.as_str()))
    };
    if contains(&["interrupted", "user_interrupted"]) {
        event.event_type = HookEventType::Interrupt;
        event.lifecycle.turn_disposition = TurnDisposition::UserInterrupted;
    } else if contains(&[
        "waiting_on_user_input",
        "awaiting_input",
        "request_user_input",
    ]) {
        if has_wait_token(event) {
            event.lifecycle.wait_kind = Some(WaitKind::Input);
        }
    } else if contains(&[
        "waiting_on_approval",
        "awaiting_approval",
        "permission_request",
        "plan_approval",
    ]) && has_wait_token(event)
    {
        event.lifecycle.wait_kind = Some(WaitKind::Approval);
    }
}
