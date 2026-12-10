//! The door's own answers: refusals, retry envelopes and the fail-safe and graceful
//! bodies it builds without the adapter (Python's `hook_responses.py`).
//!
//! The graceful and block bodies use the route's provider-neutral shapes. The provider
//! translations of those bodies are owed with their recorded rows (plan-drift row 258).

use axum::body::Body;
use axum::http::{HeaderValue, Response, StatusCode, header};
use gobby_core::hook_ledger::HookMachineMismatch;
use serde_json::{Map, Value, json};

/// The verdict header a live decision's answer carries once the rule pass has bound it.
pub const VERDICT_HEADER: &str = "x-gobby-hook-verdict";

/// Hook types whose failures must block for safety (Python's `FAIL_SAFE_HOOK_TYPES`).
const FAIL_SAFE_HOOK_TYPE: &str = "stop";

/// A JSON response with `status`.
pub fn json(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// FastAPI's `HTTPException` shape.
pub fn detail(status: StatusCode, message: &str) -> Response<Body> {
    json(status, &json!({"detail": message}))
}

/// 403: the envelope does not name the admitted machine.
pub fn machine_mismatch() -> Response<Body> {
    json(
        StatusCode::FORBIDDEN,
        &json!({"code": HookMachineMismatch::CODE}),
    )
}

/// 503 with no retry fields: no adapter execution is bound. It is never an allow.
pub fn manager_unavailable() -> Response<Body> {
    detail(
        StatusCode::SERVICE_UNAVAILABLE,
        "HookManager not initialized",
    )
}

/// 503 retry envelope of `kind`.
pub fn retry(kind: &str) -> Response<Body> {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({"status": "retry", "retry_kind": kind}),
    )
}

/// 503 ingress backpressure retry with its `reason`.
pub fn backpressure(reason: &str) -> Response<Body> {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({"status": "retry", "retry_kind": "ingress_backpressure", "reason": reason}),
    )
}

/// 409 for a duplicate envelope the ledger will not run again.
pub fn duplicate(status: &str, reason: &str) -> Response<Body> {
    json(
        StatusCode::CONFLICT,
        &json!({"status": status, "reason": reason}),
    )
}

/// An answer that lets the tool proceed and says why (`_graceful_error_response`).
pub fn graceful(error: &str) -> Map<String, Value> {
    let message =
        format!("Gobby hook error (non-fatal): {error}. Tool execution will proceed normally.");
    object(json!({"continue": true, "systemMessage": message}))
}

/// A fail-safe block (`_hook_block_response` without a translating adapter).
pub fn block(reason: &str) -> Map<String, Value> {
    object(json!({"continue": false, "decision": "block", "reason": reason}))
}

/// Whether a failure of this hook must block (`_is_fail_safe_hook`).
pub fn is_fail_safe(hook_type: &str, critical: bool) -> bool {
    critical || hook_type.to_lowercase() == FAIL_SAFE_HOOK_TYPE
}

/// The answer to an adapter failure (`_hook_exception_response`).
pub fn exception(hook_type: &str, critical: bool, error: &str) -> Map<String, Value> {
    if !is_fail_safe(hook_type, critical) {
        return graceful(error);
    }
    block(&format!(
        "Gobby hook evaluation failed: {error}; blocking this critical hook for safety. \
         Try again after the daemon recovers."
    ))
}

/// Whether an adapter result already denies the operation (`_result_encodes_denial`).
pub fn encodes_denial(result: &Map<String, Value>) -> bool {
    let is = |value: Option<&Value>, word: &str| {
        value
            .and_then(Value::as_str)
            .is_some_and(|text| text.to_lowercase() == word)
    };
    if result.get("continue") == Some(&Value::Bool(false)) {
        return true;
    }
    if is(result.get("decision"), "block") || is(result.get("decision"), "deny") {
        return true;
    }
    if is(result.get("permissionDecision"), "deny") {
        return true;
    }
    let Some(output) = result.get("hookSpecificOutput").and_then(Value::as_object) else {
        return false;
    };
    output
        .get("decision")
        .and_then(Value::as_object)
        .and_then(|decision| decision.get("behavior"))
        == Some(&Value::String("deny".to_owned()))
        || is(output.get("permissionDecision"), "deny")
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}
