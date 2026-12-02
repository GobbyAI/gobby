//! Python's REST tool-route answers: the route refusals, the stale wrapper's wait-tool
//! result, the shapes `_process_tool_proxy_result` gives a call's result, the call
//! counters, and the too-large answer to a request over the outbound bound.

use std::sync::OnceLock;

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Response, StatusCode};
use gobby_core::family::FamilyContext;
use gobby_core::json::Json;
use gobby_core::tool_error_text::{extract_error_snippet, render_bounded_identity};
use gobby_core::tool_outcomes::{ToolOutcomeStatus, classify_raw_tool_result};
use serde::Deserialize;
use serde_json::{Value, json};

/// The wrapper contract gmcp and Python share.
const WRAPPER_CONTRACT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gmcp/contracts/mcp_wrapper.v1.json"
));

/// The guidance of a request over the outbound bound. The keys beside it are those of a
/// result over the storage cap; this text describes a request, which was never sent.
const REQUEST_TOO_LARGE_GUIDANCE: &str = "The request is over the 16 MiB bound on a tool call \
     sent to the backend. Nothing was sent and the tool did not run. Send a smaller request.";

/// The family label the call counters carry.
const COUNTER_FAMILY: &str = "mcp_gateway";

/// The wrapper contract's wait tools and protocol.
#[derive(Deserialize)]
struct Contract {
    protocol_version: String,
    stale_error_code: String,
    wait_tool_names: Vec<String>,
}

fn contract() -> &'static Contract {
    static CONTRACT: OnceLock<Contract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(WRAPPER_CONTRACT).expect("the bundled wrapper contract parses")
    })
}

/// The call counters Python's REST routes move.
#[derive(Debug, Clone, Copy)]
pub(super) enum Counter {
    /// Every call a route answers.
    Total,
    /// A call whose result classifies as succeeded.
    Succeeded,
    /// A call whose result classifies as failed.
    Failed,
}

/// Moves `counter` by one.
pub(super) fn count(context: &FamilyContext, counter: Counter) {
    let name = match counter {
        Counter::Total => "mcp_tool_calls_total",
        Counter::Succeeded => "mcp_tool_calls_succeeded_total",
        Counter::Failed => "mcp_tool_calls_failed_total",
    };
    context.logger(COUNTER_FAMILY).inc_counter(name, 1);
}

/// A JSON answer with `status` and `body`.
pub(super) fn answer(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// A 200 answer of `body`.
pub(super) fn ok(body: &Value) -> Response<Body> {
    answer(StatusCode::OK, body)
}

/// FastAPI's rendering of an `HTTPException` with `status` and the detail
/// `{"success": false, "error": error}`.
pub(super) fn refused(status: StatusCode, error: &str) -> Response<Body> {
    answer(
        status,
        &json!({"detail": {"success": false, "error": error}}),
    )
}

/// FastAPI's rendering of the route's unexpected error (`execution.py:695`, `:705`).
pub(super) fn internal_error() -> Response<Body> {
    answer(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({"detail": "Internal server error"}),
    )
}

/// Whether the answer to a call that was not dispatched is Python's `SERVER_NOT_FOUND` for
/// `server`, the caller's own. Python's call route answers a caller's server that it neither
/// resolves nor holds as internal as an unknown server before any pass
/// (`execution.py:630-645`). An internal server is always dispatchable
/// (`tool_execution.py:117-121`), so it never answers this. A decision rewritten to another
/// server names that server instead.
pub(super) fn names_no_server(answer: &Value, server: &str) -> bool {
    answer.get("success") == Some(&Value::Bool(false))
        && answer.get("error_code").and_then(Value::as_str) == Some("SERVER_NOT_FOUND")
        && answer.get("server_name").and_then(Value::as_str) == Some(server)
}

/// The 413 a body over the inbound bound gets.
pub(super) fn body_too_large() -> Response<Body> {
    answer(
        StatusCode::PAYLOAD_TOO_LARGE,
        &json!({"detail": "Request body too large"}),
    )
}

/// Python's answer to a wait tool called through a wrapper whose protocol version does not
/// match, or `None` when the call may proceed (`mcp_wrapper_protocol_mismatch_result`).
pub(super) fn stale_wrapper(tool: &str, provided: Option<&str>) -> Option<Value> {
    let contract = contract();
    if !contract.wait_tool_names.iter().any(|name| name == tool)
        || provided == Some(contract.protocol_version.as_str())
    {
        return None;
    }
    Some(json!({
        "success": false,
        "error_code": contract.stale_error_code,
        "error": "Gobby MCP stdio wrapper protocol version is missing or incompatible. \
                  Restart the MCP client session before running wait tools.",
        "tool_name": tool,
        "provided_wrapper_protocol_version": provided,
        "expected_wrapper_protocol_version": contract.protocol_version,
        "restart_required": true,
    }))
}

/// The answer to a call whose request to the backend, `chars` characters long, is over the
/// outbound bound: exactly the keys of gcore's envelope for a result over the storage cap,
/// counted in characters as it counts them.
pub(super) fn request_too_large(server: &str, tool: &str, chars: usize) -> Value {
    json!({
        "offloaded": false,
        "stored": false,
        "reason": "too_large",
        "server_name": render_bounded_identity(server),
        "tool_name": render_bounded_identity(tool),
        "content_kind": "json",
        "total_chars": chars,
        "stored_chars": 0,
        "retrieval_available": false,
        "guidance": REQUEST_TOO_LARGE_GUIDANCE,
    })
}

/// A call's result as Python's REST routes answer it (`_process_tool_proxy_result`), with
/// the succeeded or failed counter moved. A failed MCP tool result, or any failed result
/// that is not an object, is wrapped with its error snippet; a failed object answers itself
/// with `success` false; a success that does not report `success: true` is wrapped.
pub(super) fn shaped(context: &FamilyContext, result: Value, tool_result: bool) -> Value {
    if classify_raw_tool_result(&result).status == ToolOutcomeStatus::Failed {
        count(context, Counter::Failed);
        return match result {
            Value::Object(mut failed) if !tool_result => {
                failed.insert("success".into(), Value::Bool(false));
                Value::Object(failed)
            }
            other => json!({
                "error": extract_error_snippet(&Json::from(&other)),
                "result": other,
                "success": false,
            }),
        };
    }
    count(context, Counter::Succeeded);
    if result.get("success") == Some(&Value::Bool(true)) && !tool_result {
        return result;
    }
    json!({"success": true, "result": result})
}
