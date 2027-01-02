//! The discovery meta-tools as Python's `/mcp` serves them: `list_tools` for a server and
//! `get_tool_schema` for a server:tool, answered natively only for Native entries and only
//! behind the caller-session gate `call_tool` uses.
//!
//! The registry alone never proves a server complete, since Python can serve tools it does
//! not hold, so a server with a Native entry is listed from Python's own list, fetched
//! through the internal caller, with each Native entry overlaid by name in Python's order
//! and the Native tools Python does not list appended in registry order; Python records
//! the server it lists. When Python answers that it does not know the server, the Native
//! entries answer alone, and the server is recorded for the resolved caller session after
//! the commit, as Python records a server it lists; any other answer to the fetch relays
//! the request whole. A Native schema is answered from the registry, and its lease is
//! recorded for the resolved caller session after the fence commit; a session that went
//! stale before the write keeps the answer and records nothing. Neither runs a policy pass,
//! as in Python.
//!
//! A discovery call relays whole, before any probe, when its server (for `list_tools`) has
//! no Native tool or its server:tool (for `get_tool_schema`) is not Native, when a
//! parameter is one the SDK refuses, and when it names no caller session or one that does
//! not resolve.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use gobby_core::mcp::RegisteredTool;
use serde_json::{Map, Value, json};

use super::call_tool::text_param;
use super::dispatch::CallContext;
use super::intercept::{Call, sse};
use super::resolve;
use super::routing::Dispatch;
use super::session::{correlated, in_session, success};
use super::surface::BODY_CAP;

/// The longest brief Python's progressive discovery gives.
const BRIEF_LIMIT: usize = 100;

/// The prefix of every list fetch's JSON-RPC id.
const FETCH_ID_PREFIX: &str = "gw-list-";

/// How long a list fetch waits for Python's answer.
const FETCH_DEADLINE: Duration = Duration::from_secs(5);

/// The number of the last list fetch, for its JSON-RPC id.
static FETCHES: AtomicU64 = AtomicU64::new(0);

/// The native answer to `list_tools` request `id` with `parameters`, or `None` when it
/// relays.
pub(super) async fn list_tools(
    call: &Call<'_>,
    id: &Value,
    parameters: &Map<String, Value>,
) -> Option<Response<Body>> {
    // Python lists the alias's target and records the name the caller gave; the fetch
    // carries the caller's arguments, since Python replaces the alias itself.
    let server = text_param(parameters, "server_name")??;
    let target = resolve::resolve(call.tools.table(), &server).server;
    let native = native_tools(call, &target);
    let inventory = call
        .is_native_transport()
        .then(|| call.tools.worker_inventory())
        .flatten();
    let worker = inventory
        .as_ref()
        .and_then(|inventory| inventory.get(&target));
    if native.is_empty() && worker.is_none() {
        return None;
    }
    let context = caller(call, parameters).await?;
    let ticket = call.ticket().await?;
    let _request = (!call.is_native_transport()).then(|| call.table.request(call.session));
    let (tools, alone) = if call.is_native_transport() {
        let mut tools: Map<String, Value> = worker
            .into_iter()
            .flatten()
            .map(|(name, tool)| (name.clone(), json!({"name": name, "brief": tool["brief"]})))
            .collect();
        tools.extend(
            native
                .into_iter()
                .map(|tool| (tool.name().into(), entry(tool))),
        );
        (tools.into_values().collect(), true)
    } else {
        overlay(&fetch(call, parameters).await?, &target, &native)?
    };
    if alone
        && let Some(leases) = call.tools.leases()
        && let Ok(_effect) = call.table.commit(&ticket)
    {
        leases.observe_server(&context.session_id, &server).await;
    }
    let count = tools.len();
    Some(answer(
        id,
        call.session,
        json!({"success": true, "tools": tools, "tool_count": count}),
    ))
}

/// The native answer to `get_tool_schema` request `id` with `parameters`, or `None` when it
/// relays. With no lease writer bound the lookup relays, so Python writes its lease.
pub(super) async fn get_tool_schema(
    call: &Call<'_>,
    id: &Value,
    parameters: &Map<String, Value>,
) -> Option<Response<Body>> {
    let server = text_param(parameters, "server_name")??;
    let tool = text_param(parameters, "tool_name")??;
    // Python looks the alias's target up and records the lease under the caller's name.
    let target = resolve::routed(call.tools.table(), &server, &tool);
    let described = if matches!(
        call.tools.table().resolved_dispatch(&target, &tool),
        Dispatch::Native(_)
    ) {
        schema(call.tools.registry().tool(&target, &tool)?)
    } else if call.is_native_transport() {
        let inventory = call.tools.worker_inventory()?;
        let mut described = inventory
            .get(call.tools.internal_alias(&target))?
            .get(&tool)?
            .clone();
        described.as_object_mut()?.remove("brief");
        described
    } else {
        return None;
    };
    let leases = call.tools.leases()?;
    let context = caller(call, parameters).await?;
    let ticket = call.ticket().await?;
    let payload = json!({"success": true, "tool": described});
    match call.table.fence(&ticket).await {
        Ok(_effect) => leases.record(&context.session_id, &server, &tool).await,
        Err(_) => leases.skip(&server, &tool),
    }
    Some(answer(id, call.session, payload))
}

/// Python's progressive-discovery brief of an internal tool (`_generate_brief`): the tool's
/// own brief cut to 100 characters, or the first sentence of its description followed by
/// the required parameter names, cut to 100 characters.
pub fn brief(description: &str, brief: Option<&str>, input_schema: &Value) -> String {
    if let Some(brief) = brief.filter(|brief| !brief.is_empty()) {
        return cut(brief, BRIEF_LIMIT);
    }
    let description = if description.is_empty() {
        "No description"
    } else {
        description
    };
    let sentence = match description.find('.') {
        Some(end) => &description[..=end],
        None => description,
    };
    let sentence = sentence.trim_matches(python_space);
    let required: Vec<&str> = input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if required.is_empty() {
        return cut(sentence, BRIEF_LIMIT);
    }
    let names = required.join(", ");
    let combined = format!("{sentence} Requires: {names}");
    if combined.chars().count() <= BRIEF_LIMIT {
        return combined;
    }
    let base = format!("{sentence} Requires: ");
    if base.chars().count() >= BRIEF_LIMIT {
        return cut(sentence, BRIEF_LIMIT);
    }
    format!("{}...", cut(&format!("{base}{names}"), BRIEF_LIMIT - 3))
}

/// The first `limit` characters of `text`, as a Python slice takes them.
fn cut(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Whether Python's `str.strip` strips `c`: Unicode whitespace and the four ASCII
/// information separators.
fn python_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// The registry tools of `server` that are compiled Native, in registry order.
fn native_tools<'a>(call: &'a Call<'_>, server: &str) -> Vec<&'a RegisteredTool> {
    let table = call.tools.table();
    call.tools
        .registry()
        .tools(server)
        .filter(|tool| matches!(table.dispatch(server, tool.name()), Dispatch::Native(_)))
        .collect()
}

/// The context of the caller session the call names, under Python's caller-session rules.
/// `None`, so the call relays, when it names none, names one the SDK refuses, or names one
/// that does not resolve.
async fn caller(call: &Call<'_>, parameters: &Map<String, Value>) -> Option<CallContext> {
    let reference = text_param(parameters, "session_id")??;
    if reference.is_empty() {
        return None;
    }
    call.tools
        .sessions()
        .resolve(call.parts, &reference, None)
        .await
}

/// A Native tool's entry in a list: its name and Python's brief of it.
pub(crate) fn entry(tool: &RegisteredTool) -> Value {
    json!({
        "name": tool.name(),
        "brief": brief(tool.description(), tool.brief(), tool.input_schema()),
    })
}

/// A Native tool's schema as Python's internal registry gives it.
pub(crate) fn schema(tool: &RegisteredTool) -> Value {
    let mut described = json!({
        "name": tool.name(),
        "description": tool.description(),
        "inputSchema": tool.input_schema(),
    });
    if let (Some(output), Value::Object(map)) = (tool.output_schema(), &mut described) {
        map.insert("outputSchema".into(), output.clone());
    }
    described
}

/// Python's list `payload` of `server` with the `native` tools overlaid: Python's entries in
/// its order with each Native one taking the registry's entry, then the Native tools Python
/// did not list. When Python does not know the server, the Native tools alone. Paired with
/// whether the Native tools answered alone. `None`, so the call relays, for any other
/// payload.
fn overlay(
    payload: &Value,
    server: &str,
    native: &[&RegisteredTool],
) -> Option<(Vec<Value>, bool)> {
    if payload.get("success") != Some(&Value::Bool(true)) {
        return not_found(payload, server)
            .then(|| (native.iter().map(|tool| entry(tool)).collect(), true));
    }
    let mut listed = HashSet::new();
    let mut tools: Vec<Value> = payload
        .get("tools")?
        .as_array()?
        .iter()
        .map(|item| {
            let name = item.get("name").and_then(Value::as_str);
            match native.iter().find(|tool| Some(tool.name()) == name) {
                Some(tool) => {
                    listed.insert(tool.name());
                    entry(tool)
                }
                None => item.clone(),
            }
        })
        .collect();
    tools.extend(
        native
            .iter()
            .filter(|tool| !listed.contains(tool.name()))
            .map(|tool| entry(tool)),
    );
    Some((tools, false))
}

/// Whether `payload` is Python's `list_tools` answer for a server it does not know:
/// exactly `success` false, no tools, and the not-found error for `server`, with or without
/// its suggestion. A refusal, a discovery error or any other failure is not.
fn not_found(payload: &Value, server: &str) -> bool {
    let Some(map) = payload.as_object() else {
        return false;
    };
    let empty = map
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let Some(error) = map.get("error").and_then(Value::as_str) else {
        return false;
    };
    let named = |prefix: String| {
        error == prefix
            || error
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_prefix(". Did you mean '"))
                .is_some_and(|rest| rest.ends_with("'?"))
    };
    map.len() == 3
        && empty
        && (named(format!("Server '{server}' not found"))
            || named(format!("Internal server '{server}' not found")))
}

/// Python's own `list_tools` answer to the call's `arguments`, fetched in the call's session
/// through the internal caller on the current request's credentials: the payload of the
/// correlated success, a result with no error member beside it. `None` for any other
/// answer.
async fn fetch(call: &Call<'_>, arguments: &Map<String, Value>) -> Option<Value> {
    let number = FETCHES.fetch_add(1, Ordering::Relaxed) + 1;
    let id = Value::String(format!("{FETCH_ID_PREFIX}{number}"));
    let message = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": "list_tools", "arguments": arguments},
    });
    let outbound = in_session(call.parts, call.session, &message)?;
    let answered = tokio::time::timeout(FETCH_DEADLINE, async {
        let response = call
            .table
            .internal()?
            .forward(call.parts, outbound)
            .await
            .ok()?;
        if response.status() != StatusCode::OK {
            return None;
        }
        correlated(response, &id, BODY_CAP).await
    })
    .await
    .ok()??;
    let result = success(&answered)?;
    if !matches!(result.get("isError"), None | Some(Value::Bool(false))) {
        return None;
    }
    result.get("structuredContent").cloned()
}

/// The SDK's answer carrying discovery `payload`: the payload as indented JSON text,
/// `isError` false, and the payload again as `structuredContent`.
pub(super) fn answer(id: &Value, session: &str, payload: Value) -> Response<Body> {
    let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
    sse(
        id,
        session,
        json!({
            "content": [{"text": text, "type": "text"}],
            "isError": false,
            "structuredContent": payload,
        }),
    )
}
