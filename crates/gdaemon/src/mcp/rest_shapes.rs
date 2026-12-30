//! Python's REST tool-route answers: the route refusals, the stale wrapper's wait-tool
//! result, the shapes `_process_tool_proxy_result` gives a call's result, the call
//! counters, the too-large answer to a request over the outbound bound, and the list
//! routes' overlay of Native entries on Python's lists.

use std::collections::HashSet;
use std::sync::OnceLock;

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Response, StatusCode};
use gobby_core::admission::py_strip;
use gobby_core::family::FamilyContext;
use gobby_core::json::Json;
use gobby_core::mcp::RegisteredTool;
use gobby_core::tool_error_text::{extract_error_snippet, render_bounded_identity};
use gobby_core::tool_outcomes::{ToolOutcomeStatus, classify_raw_tool_result};
use serde::Deserialize;

/// The admission gate's refusal, built here: a refusal the endpoint relays answers this
/// copy, so no field of the backend's body reaches the caller.
pub(super) use crate::admin_lifecycle::bodies::shutdown_in_progress;

use super::compat_client::ServerResolution;
use super::discovery::brief;
use super::intercept::NativeTools;
use super::proxy_backend::{RestAnswer, RestForm};
use super::request_budget::{tag_deadline, tag_reply};
use super::routing::Backend;
use serde_json::{Value, json};

/// Render the gateway's reply without importing transport response headers.
pub(super) fn dispatch_reply(
    state: &crate::front_door::FrontDoorState,
    answer: RestAnswer,
) -> Response<Body> {
    match answer.form {
        RestForm::BackendUnavailable => state.backend_unavailable(),
        RestForm::RequestTooLarge => tag_reply(&answer.result),
        RestForm::InternalError => internal_error(),
        RestForm::ShutdownRefusal => shutdown_in_progress(),
        RestForm::DeadlineElapsed => tag_deadline(&answer.result),
        RestForm::ToolResult => tag_reply(&shape(answer.result, true)),
        RestForm::Plain | RestForm::Answered => tag_reply(&shape(answer.result, false)),
    }
}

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
    extended_timeout_tool_names: Vec<String>,
}

pub(super) fn ordinary_wrapper_tool(tool: &str) -> bool {
    let contract = contract();
    !contract
        .wait_tool_names
        .iter()
        .chain(&contract.extended_timeout_tool_names)
        .any(|name| name == tool)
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

/// The call route's answer from Python's checks of the caller's `server`, made before any
/// pass, or `None` when the call proceeds, renamed to the name the route resolved:
/// - a server the caller's scope does not resolve answers the route's 200 unknown-server
///   body, counted in the total only (`execution.py`, `call_mcp_tool`);
/// - a server the dispatch project does not resolve answers the service's undispatched
///   result as the route shapes a failure (`tool_execution.py`, `_call_tool_impl`).
pub(super) fn server_checks(
    checks: Option<&ServerResolution>,
    server: &mut String,
) -> Option<Response<Body>> {
    let checks = checks?;
    let Some(route) = &checks.route else {
        return Some(unknown_server_reply(server));
    };
    if let Some(unresolved) = &checks.unresolved {
        return Some(super::request_budget::tag_reply(&shape(
            unresolved.clone(),
            false,
        )));
    }
    server.clone_from(route);
    None
}

pub(super) fn unknown_server_reply(server: &str) -> Response<Body> {
    let error = format!("Unknown MCP server: '{server}'");
    ok(&json!({"success": false, "error": error}))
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

/// The Native entries of `server`, or of every registry server, by server in registry
/// order: each `{name, brief}` as Python's internal registry lists it. Servers with none are
/// left out.
pub(super) fn native_entries(
    tools: &NativeTools,
    server: Option<String>,
) -> Vec<(String, Vec<Value>)> {
    let (registry, table) = (tools.registry(), tools.table());
    let servers: Vec<String> = match server {
        Some(server) => vec![server],
        None => registry
            .servers()
            .map(|(server, _)| server.to_owned())
            .collect(),
    };
    servers
        .into_iter()
        .map(|server| {
            let entries = registry
                .tools(&server)
                .filter(|tool| table.backend(&server, tool.name()) == Backend::Native)
                .map(|tool| {
                    let brief = brief(tool.description(), tool.brief(), tool.input_schema());
                    json!({"name": tool.name(), "brief": brief})
                })
                .collect();
            (server, entries)
        })
        .filter(|(_, entries): &(String, Vec<Value>)| !entries.is_empty())
        .collect()
}

/// The servers, `server` or every one, whose Compare entries a list route compares, in
/// table order without repeats.
pub(super) fn compare_servers(tools: &NativeTools, server: Option<&str>) -> Vec<String> {
    let mut servers: Vec<String> = Vec::new();
    for (key, backend) in tools.table().entries() {
        if backend == Backend::Compare
            && server.is_none_or(|server| server == key.server)
            && !servers.contains(&key.server)
        {
            servers.push(key.server.clone());
        }
    }
    servers
}

/// Python's answer to `POST /api/mcp/tools/schema` for a registered tool of `server`
/// (`execution.py:441-457`): its name, input schema and server, and its description when it
/// has one.
pub(super) fn described(registered: &RegisteredTool, server: &str) -> Value {
    let mut described = serde_json::Map::new();
    described.insert("success".into(), json!(true));
    described.insert("name".into(), json!(registered.name()));
    described.insert("inputSchema".into(), registered.input_schema().clone());
    described.insert("server".into(), json!(server));
    if !registered.description().is_empty() {
        described.insert("description".into(), json!(registered.description()));
    }
    Value::Object(described)
}

/// One server's list with that server's `native` entries overlaid by name: Python's entries
/// in its order, each Native one taking the registry's entry, then the Native entries
/// Python did not list, in registry order.
fn overlaid(python: &[Value], native: &[Value]) -> Vec<Value> {
    fn name(entry: &Value) -> Option<&str> {
        entry.get("name").and_then(Value::as_str)
    }
    let mut listed = HashSet::new();
    let mut tools: Vec<Value> = python
        .iter()
        .map(|item| {
            let own = native
                .iter()
                .find(|entry| name(item).is_some() && name(entry) == name(item));
            match own {
                Some(entry) => {
                    listed.insert(name(entry));
                    entry.clone()
                }
                None => item.clone(),
            }
        })
        .collect();
    tools.extend(
        native
            .iter()
            .filter(|entry| !listed.contains(&name(entry)))
            .cloned(),
    );
    tools
}

/// Python's answer to `GET /api/mcp/{server}/tools` (`list_mcp_tools`) with `server`'s
/// `native` entries overlaid, paired with whether they answered alone. Python's list takes
/// the overlay and a recounted `tool_count`. Python's answers for a server it does not know
/// give way to the Native entries alone: the internal not-found (`execution.py:286-290`)
/// and the 404 unknown server (`:303-307`). `None` for any other answer, which stands.
pub(super) fn overlay_server(
    status: u16,
    answer: &Value,
    server: &str,
    native: &[Value],
) -> Option<(Value, bool)> {
    if status == 200 && answer.get("success") == Some(&Value::Bool(true)) {
        let mut listed = answer.as_object()?.clone();
        let tools = overlaid(listed.get("tools")?.as_array()?, native);
        listed.insert("tool_count".into(), json!(tools.len()));
        listed.insert("tools".into(), Value::Array(tools));
        return Some((Value::Object(listed), false));
    }
    unknown_server(status, answer, server).then(|| {
        let alone = json!({"success": true, "tools": native, "tool_count": native.len()});
        (alone, true)
    })
}

/// Whether Python's answer to `GET /api/mcp/{server}/tools` says it does not know `server`:
/// the internal not-found (`execution.py:286-290`) or the 404 unknown server (`:303-307`).
pub(super) fn unknown_server(status: u16, answer: &Value, server: &str) -> bool {
    let unknown = format!("Unknown MCP server: '{server}'");
    let internal = format!("Internal server '{server}' not found");
    (status == 404 && *answer == json!({"detail": {"success": false, "error": unknown}}))
        || (status == 200 && *answer == json!({"success": false, "error": internal}))
}

/// The server and tool Python's schema route looks up for the names a request gives
/// (`_normalize_schema_ref`, `execution.py:61`): both stripped, and a wrapped tool name
/// `mcp__<server>__<tool>` unwrapped, its server taken only when the request names the
/// proxy namespace or no server of its own.
pub(super) fn schema_ref<'a>(server: &'a str, tool: &'a str) -> (&'a str, &'a str) {
    let (server, tool) = (py_strip(server), py_strip(tool));
    match tool
        .strip_prefix("mcp__")
        .and_then(|wrapped| wrapped.split_once("__"))
    {
        Some((wrapped_server, wrapped_tool))
            if !wrapped_server.is_empty() && !wrapped_tool.is_empty() =>
        {
            let own = !matches!(server, "" | "?" | "gobby");
            (if own { server } else { wrapped_server }, wrapped_tool)
        }
        _ => (server, tool),
    }
}

/// Python's answer to `GET /api/mcp/tools` (`list_all_mcp_tools`, `discovery.py:221-322`)
/// with each server's `native` entries overlaid on that server's list, or listed after
/// Python's servers when Python lists none. `None` for any other answer, which stands.
pub(super) fn overlay_all(
    status: u16,
    answer: &Value,
    native: &[(String, Vec<Value>)],
) -> Option<Value> {
    if status != 200 || answer.get("success") != Some(&Value::Bool(true)) {
        return None;
    }
    let mut listed = answer.as_object()?.clone();
    let Value::Object(servers) = listed.get_mut("tools")? else {
        return None;
    };
    for (server, entries) in native {
        let tools = match servers.get(server) {
            Some(Value::Array(python)) => overlaid(python, entries),
            Some(_) => return None,
            None => entries.clone(),
        };
        servers.insert(server.clone(), Value::Array(tools));
    }
    Some(Value::Object(listed))
}

/// A call's result as Python's REST routes answer it (`_process_tool_proxy_result`), with
/// the succeeded or failed counter moved. A failed MCP tool result, or any failed result
/// that is not an object, is wrapped with its error snippet; a failed object answers itself
/// with `success` false; a success that does not report `success: true` is wrapped.
/// [`shaped`] without the counters, for replays that compare a route's answer.
pub(crate) fn shape(result: Value, tool_result: bool) -> Value {
    if classify_raw_tool_result(&result).status == ToolOutcomeStatus::Failed {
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
    if result.get("success") == Some(&Value::Bool(true)) && !tool_result {
        return result;
    }
    json!({"success": true, "result": result})
}
