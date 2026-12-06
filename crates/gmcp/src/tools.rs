//! The tools that forward to the daemon, each built the way its `DaemonProxy` method builds it.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Map, Value, json};

use crate::daemon::{Dialer, RequestOptions};
use crate::shaping::{compact_server_list, strip_none, tool_schema};

/// The answer `init_project` gives without a request.
const INIT_PROJECT_ERROR: &str =
    "Project initialization requires CLI access. Use 'gobby init' command instead.";

/// Recommendations and searches get longer than the 30 s default.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs the named tool with its validated arguments and returns the answer as JSON.
pub fn call(dialer: &Dialer, name: &str, arguments: &Value) -> Value {
    let session = arguments["session_id"].as_str();
    match name {
        "list_mcp_servers" => {
            let answer = dialer.request("GET", "/api/mcp/servers", None, scoped(session));
            compact_server_list(answer)
        }
        "list_tools" => {
            let server = text(arguments, "server_name");
            if server.is_empty() {
                return list_all_tools(dialer, session);
            }
            if is_dot_segment(server) {
                return refusal("server_name must name one server");
            }
            let timeouts = discovery_timeouts(dialer, session);
            let path = format!("/api/mcp/{}/tools", quote(server));
            strip_none(dialer.request(
                "GET",
                &path,
                None,
                discovery_options(&timeouts, server, session),
            ))
        }
        "get_tool_schema" => {
            let server_name = text(arguments, "server_name");
            let timeouts = discovery_timeouts(dialer, session);
            let body = json!({"server_name": server_name, "tool_name": arguments["tool_name"]});
            let answer = dialer.request(
                "POST",
                "/api/mcp/tools/schema",
                Some(&body),
                discovery_options(&timeouts, server_name, session),
            );
            tool_schema(answer)
        }
        "recommend_tools" => {
            let body = json!({
                "task_description": arguments["task_description"],
                "agent_id": arguments["agent_id"],
                "search_mode": arguments["search_mode"],
                "top_k": arguments["top_k"],
                "min_similarity": arguments["min_similarity"],
                "cwd": cwd(dialer),
            });
            let options = RequestOptions {
                timeout: SEARCH_TIMEOUT,
                ..RequestOptions::default()
            };
            dialer.request("POST", "/api/mcp/tools/recommend", Some(&body), options)
        }
        "search_tools" => {
            let body = json!({
                "query": arguments["query"],
                "top_k": arguments["top_k"],
                "min_similarity": arguments["min_similarity"],
                "server": arguments["server_name"],
                "cwd": cwd(dialer),
            });
            let options = RequestOptions {
                timeout: SEARCH_TIMEOUT,
                ..RequestOptions::default()
            };
            dialer.request("POST", "/api/mcp/tools/search", Some(&body), options)
        }
        "add_mcp_server" => {
            // Python drops every unset field and adds the caller's project id.
            let mut body: Map<String, Value> = arguments
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if let Some(project) = dialer.caller_project_id() {
                body.insert("project_id".into(), json!(project));
            }
            let body = Value::Object(body);
            dialer.request("POST", "/api/mcp/servers", Some(&body), scoped(None))
        }
        "remove_mcp_server" => {
            let name = text(arguments, "name");
            if name.is_empty() || is_dot_segment(name) {
                return refusal("name must name one server");
            }
            let project = dialer.caller_project_id();
            let mut params = vec![("scope", text(arguments, "scope"))];
            if let Some(project) = project.as_deref() {
                params.push(("project_id", project));
            }
            let options = RequestOptions {
                params: &params,
                ..RequestOptions::default()
            };
            let path = format!("/api/mcp/servers/{}", quote(name));
            dialer.request("DELETE", &path, None, options)
        }
        "import_mcp_server" => dialer.request(
            "POST",
            "/api/mcp/servers/import",
            Some(arguments),
            scoped(None),
        ),
        "set_variable" | "get_variable" => {
            let target = text(arguments, "session_id");
            if target.is_empty() || is_dot_segment(target) {
                return refusal("session_id must name one session");
            }
            let (action, body) = if name == "set_variable" {
                let body = json!({
                    "name": arguments["name"],
                    "value": arguments["value"],
                    "scope": arguments["scope"],
                });
                ("set", body)
            } else {
                let body = json!({
                    "name": arguments["name"],
                    "scope": "session",
                    "brief": arguments["brief"],
                });
                ("get", body)
            };
            let path = format!("/api/sessions/{}/variables/{action}", quote(target));
            // The target lives in the path only; the caller is the environment or terminal session.
            dialer.request("POST", &path, Some(&body), scoped(None))
        }
        "init_project" => refusal(INIT_PROJECT_ERROR),
        _ => refusal(&format!("Unknown tool: {name}")),
    }
}

/// The answer for a call refused before any request.
fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

/// A validated string argument.
fn text<'a>(arguments: &'a Value, key: &str) -> &'a str {
    arguments[key].as_str().unwrap_or_default()
}

/// Lists the tools of every server in the status map, dropping the servers whose listing fails.
fn list_all_tools(dialer: &Dialer, session: Option<&str>) -> Value {
    let status = dialer.request("GET", "/api/admin/status", None, scoped(session));
    if status.get("success") == Some(&Value::Bool(false)) {
        return status;
    }
    let timeouts = discovery_timeouts(dialer, session);
    let mut servers = Vec::new();
    if let Some(names) = status.get("mcp_servers").and_then(Value::as_object) {
        for name in names.keys() {
            if name.is_empty() || is_dot_segment(name) {
                continue;
            }
            let path = format!("/api/mcp/{}/tools", quote(name));
            let listing = dialer.request(
                "GET",
                &path,
                None,
                discovery_options(&timeouts, name, session),
            );
            if listing.get("success") == Some(&Value::Bool(true)) {
                let tools = listing.get("tools").cloned().unwrap_or_else(|| json!([]));
                servers.push(json!({"name": name, "tools": tools}));
            }
        }
    }
    strip_none(json!({"success": true, "servers": servers}))
}

fn discovery_timeouts(dialer: &Dialer, session: Option<&str>) -> BTreeMap<String, Duration> {
    let inventory = dialer.request("GET", "/api/mcp/servers", None, scoped(session));
    parse_discovery_timeouts(&inventory)
}

fn parse_discovery_timeouts(inventory: &Value) -> BTreeMap<String, Duration> {
    let mut timeouts = BTreeMap::new();
    if inventory.get("success") != Some(&Value::Bool(true)) {
        return timeouts;
    }
    if let Some(servers) = inventory.get("servers").and_then(Value::as_array) {
        for server in servers {
            if server.get("transport").and_then(Value::as_str) == Some("internal") {
                continue;
            }
            let Some(name) = server.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(budget) = server.get("discovery_timeout").and_then(Value::as_f64) else {
                continue;
            };
            if budget.is_finite() && budget > 0.0 {
                let timeout =
                    Duration::try_from_secs_f64(budget.max(30.0)).unwrap_or(Duration::MAX);
                timeouts.insert(name.to_owned(), timeout);
            }
        }
    }
    timeouts
}

fn discovery_options<'a>(
    timeouts: &BTreeMap<String, Duration>,
    server: &str,
    session: Option<&'a str>,
) -> RequestOptions<'a> {
    RequestOptions {
        timeout: timeouts
            .get(server)
            .copied()
            .unwrap_or(Duration::from_secs(30)),
        ..scoped(session)
    }
}

/// The call result for an answer: the answer as pretty JSON text, and as structured content.
pub fn envelope(answer: Value) -> CallToolResult {
    let text = serde_json::to_string_pretty(&answer).unwrap_or_else(|_| answer.to_string());
    let mut result = CallToolResult::structured(answer);
    result.content = vec![ContentBlock::text(text)];
    result
}

fn scoped(session_id: Option<&str>) -> RequestOptions<'_> {
    RequestOptions {
        session_id,
        ..RequestOptions::default()
    }
}

fn cwd(dialer: &Dialer) -> String {
    dialer.cwd().to_string_lossy().into_owned()
}

/// Percent-encodes a path segment the way Python's `quote(segment, safe="")` does.
pub(crate) fn quote(segment: &str) -> String {
    let mut quoted = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            quoted.push(char::from(byte));
        } else {
            let _ = write!(quoted, "%{byte:02X}");
        }
    }
    quoted
}

/// Whether `name` is `.` or `..`, which a URL resolves to a parent route instead of a server.
fn is_dot_segment(name: &str) -> bool {
    matches!(name, "." | "..")
}

#[cfg(test)]
#[path = "tools/tests.rs"]
mod tests;
