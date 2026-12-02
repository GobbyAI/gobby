//! Provider-to-client requests (`acp_client_requests.py`). gcore denies unless the
//! callback explicitly allows.

use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::content::{field, py_str, truthy};
use super::diagnostics::REDACTED;
use super::filesystem::{FsError, normalize_roots, read_text_file, write_text_file};
use super::protocol::Connection;
use super::session::SessionState;
use super::{AcpEvent, PreToolCallback, PreToolDecision, PreToolRequest};

const DEFAULT_DENIAL: &str = "Blocked by Gobby before_tool policy";
const CALLBACK_FAILED: &str = "Gobby pre-tool callback failed";

enum Gate {
    Allow(Option<Value>),
    Deny(String),
}

async fn gate(
    callback: Option<&PreToolCallback>,
    tool_name: &str,
    tool_input: &Value,
    tool_use_id: Option<String>,
) -> Gate {
    let Some(callback) = callback else {
        return Gate::Deny(DEFAULT_DENIAL.into());
    };
    let request = PreToolRequest {
        tool_name: tool_name.into(),
        tool_input: tool_input.clone(),
        tool_use_id,
    };
    match callback(request).await {
        Ok(Some(PreToolDecision::Allow { private_payload })) => Gate::Allow(private_payload),
        Ok(Some(PreToolDecision::Deny { reason })) => Gate::Deny(
            reason
                .map(|reason| reason.trim().to_owned())
                .filter(|reason| !reason.is_empty())
                .unwrap_or_else(|| DEFAULT_DENIAL.into()),
        ),
        Ok(None) => Gate::Deny(DEFAULT_DENIAL.into()),
        Err(_) => {
            log::warn!("ACP pre-tool callback failed for {tool_name}");
            Gate::Deny(CALLBACK_FAILED.into())
        }
    }
}

fn call_id(conn: &Connection, id: &Value, kind: &str) -> String {
    if truthy(id) {
        py_str(id)
    } else {
        format!("{kind}-{}", conn.next_id())
    }
}

/// Resolve raw roots; canonicalization is filesystem I/O, so only blocking work
/// calls this.
fn resolved_roots(roots: &[String]) -> Vec<PathBuf> {
    normalize_roots(roots.iter().map(String::as_str))
}

/// Run filesystem I/O on the blocking pool, as Python uses `asyncio.to_thread`.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, FsError> + Send + 'static,
) -> Result<T, FsError> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err((-32000, format!("filesystem worker failed: {error}"))))
}

/// An authorized `fs/write_text_file` whose call event is already queued. The
/// prompt stream runs it only after the consumer has taken that event, so the
/// call is visible before the write (`acp_client_requests.py:177-217`).
pub(crate) struct PendingWrite {
    id: Value,
    call: String,
    path: Value,
    content: Value,
    /// Raw request-time roots, resolved on the blocking pool.
    roots: Vec<String>,
    cwd: PathBuf,
}

impl PendingWrite {
    /// Write the file, answer the provider and return the result event.
    pub(crate) async fn complete(self, conn: &Connection) -> AcpEvent {
        let Self {
            id,
            call,
            path,
            content,
            roots,
            cwd,
        } = self;
        let target = path.clone();
        let written = blocking(move || {
            write_text_file(&target, &resolved_roots(&roots), Some(&cwd), &content)
        })
        .await;
        match written {
            Ok(bytes) => {
                conn.writer.result(&id, &Value::Null).await;
                AcpEvent::ToolResult(json!({
                    "call_id": call,
                    "success": true,
                    "result": {"path": path, "bytes": bytes},
                    "error": null,
                }))
            }
            Err((code, message)) => {
                conn.writer.error(&id, code, &message).await;
                AcpEvent::ToolResult(json!({
                    "call_id": call,
                    "success": false,
                    "result": null,
                    "error": message,
                }))
            }
        }
    }
}

/// Answer one provider request. Returns the consumer events it produced and an
/// authorized write still to run after those events are delivered.
pub(crate) async fn dispatch(
    conn: &Connection,
    request: &Map<String, Value>,
    callback: Option<&PreToolCallback>,
) -> (Vec<AcpEvent>, Option<PendingWrite>) {
    let id = field(request, "id").clone();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let mut events = Vec::new();
    let mut write = None;
    match method {
        "fs/read_text_file" | "fs/write_text_file" => {
            write = filesystem(conn, &id, method, request, callback, &mut events).await;
        }
        "terminal/create"
        | "terminal/output"
        | "terminal/wait_for_exit"
        | "terminal/kill"
        | "terminal/release" => {
            terminal(conn, &id, method, request, callback, &mut events).await;
        }
        "session/request_permission" => permission(conn, &id, request, callback).await,
        _ => {
            let shown = py_str(field(request, "method"));
            conn.writer
                .error(
                    &id,
                    -32601,
                    &format!("Unknown client request method: {shown}"),
                )
                .await;
        }
    }
    (events, write)
}

fn params(request: &Map<String, Value>) -> Option<&Map<String, Value>> {
    request.get("params").and_then(Value::as_object)
}

/// The request-time scope: caller roots plus accepted additional directories as
/// raw strings, and the session cwd. It does no filesystem I/O, because it runs
/// under the session-state lock on the async worker; the blocking work resolves
/// the roots with `resolved_roots`.
fn session_scope(conn: &Connection, state: &SessionState) -> (Vec<String>, PathBuf) {
    let roots = conn
        .caller_roots
        .iter()
        .chain(&state.accepted_additional)
        .cloned()
        .collect();
    let cwd = state
        .session_cwd
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| conn.cwd.clone());
    (roots, cwd)
}

async fn filesystem(
    conn: &Connection,
    id: &Value,
    method: &str,
    request: &Map<String, Value>,
    callback: Option<&PreToolCallback>,
    events: &mut Vec<AcpEvent>,
) -> Option<PendingWrite> {
    let Some(params) = params(request) else {
        conn.writer
            .error(id, -32602, &format!("{method} params must be an object"))
            .await;
        return None;
    };
    let scope = {
        let state = conn.state();
        let requested = params
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|sid| !sid.is_empty());
        match (requested, state.session_id.as_deref()) {
            (None, _) => Err("sessionId is required"),
            (Some(requested), Some(active)) if !active.is_empty() && active != requested => {
                Err("sessionId does not match the active ACP session")
            }
            _ => Ok(session_scope(conn, &state)),
        }
    };
    let (roots, cwd) = match scope {
        Ok(scope) => scope,
        Err(refusal) => {
            conn.writer.error(id, -32602, refusal).await;
            return None;
        }
    };
    if method == "fs/read_text_file" {
        let (path, line, limit) = (
            field(params, "path").clone(),
            field(params, "line").clone(),
            field(params, "limit").clone(),
        );
        let read = blocking(move || {
            read_text_file(&path, &resolved_roots(&roots), Some(&cwd), &line, &limit)
        })
        .await;
        match read {
            Ok(content) => conn.writer.result(id, &json!({"content": content})).await,
            Err((code, message)) => conn.writer.error(id, code, &message).await,
        }
        return None;
    }
    let path = field(params, "path").clone();
    let content = field(params, "content").clone();
    let tool_input = json!({"path": path, "content": content});
    let call = call_id(conn, id, "fs-write");
    let payload = match gate(callback, "write_text_file", &tool_input, Some(call.clone())).await {
        Gate::Deny(reason) => {
            conn.writer.error(id, -32000, &reason).await;
            return None;
        }
        Gate::Allow(payload) => payload,
    };
    events.push(AcpEvent::ToolCall(json!({
        "call_id": call,
        "tool_name": "write_text_file",
        "tool_input": tool_input,
        "mcp_server": conn.cli_name,
        "pre_tool_checked": true,
        "pre_tool_response": payload,
    })));
    Some(PendingWrite {
        id: id.clone(),
        call,
        path,
        content,
        roots,
        cwd,
    })
}

/// Mask terminal env values for the consumer event; names and keys stay.
fn mask_env(env: &Value) -> Value {
    match env {
        Value::Array(entries) => Value::Array(
            entries
                .iter()
                .map(|entry| match entry {
                    Value::Object(entry) if entry.contains_key("value") => {
                        let mut entry = entry.clone();
                        entry.insert("value".into(), json!(REDACTED));
                        Value::Object(entry)
                    }
                    other => other.clone(),
                })
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.keys()
                .map(|key| (key.clone(), json!(REDACTED)))
                .collect(),
        ),
        other => other.clone(),
    }
}

async fn terminal(
    conn: &Connection,
    id: &Value,
    method: &str,
    request: &Map<String, Value>,
    callback: Option<&PreToolCallback>,
    events: &mut Vec<AcpEvent>,
) {
    let Some(params) = params(request) else {
        conn.writer
            .error(id, -32602, &format!("{method} params must be an object"))
            .await;
        return;
    };
    if method == "terminal/create" {
        terminal_create(conn, id, params, callback, events).await;
        return;
    }
    let terminal_id = {
        let value = field(params, "terminalId");
        if truthy(value) {
            py_str(value)
        } else {
            String::new()
        }
    };
    if terminal_id.is_empty() {
        conn.writer
            .error(id, -32602, &format!("{method} terminalId is required"))
            .await;
        return;
    }
    let result = match method {
        "terminal/output" => conn.terminals.output(&terminal_id).await,
        "terminal/wait_for_exit" => {
            match tokio::time::timeout(
                conn.request_timeout,
                conn.terminals.wait_for_exit(&terminal_id),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    let message = format!(
                        "{method} timed out after {:.1}s",
                        conn.request_timeout.as_secs_f64()
                    );
                    conn.writer.error(id, -32000, &message).await;
                    return;
                }
            }
        }
        "terminal/kill" => conn.terminals.kill(&terminal_id).await,
        _ => conn.terminals.release(&terminal_id).await,
    };
    match result {
        Ok(result) => conn.writer.result(id, &result).await,
        Err((code, message)) => conn.writer.error(id, code, &message).await,
    }
}

async fn terminal_create(
    conn: &Connection,
    id: &Value,
    params: &Map<String, Value>,
    callback: Option<&PreToolCallback>,
    events: &mut Vec<AcpEvent>,
) {
    let Some(command) = params
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| !command.is_empty())
    else {
        conn.writer
            .error(id, -32602, "terminal/create command is required")
            .await;
        return;
    };
    let call = call_id(conn, id, "terminal");
    let or_empty = |key: &str| {
        let value = field(params, key);
        if truthy(value) {
            value.clone()
        } else {
            json!([])
        }
    };
    let tool_input = json!({
        "command": command,
        "args": or_empty("args"),
        "cwd": field(params, "cwd"),
        "env": or_empty("env"),
        "outputByteLimit": field(params, "outputByteLimit"),
    });
    if let Gate::Deny(reason) = gate(
        callback,
        "run_terminal_command",
        &tool_input,
        Some(call.clone()),
    )
    .await
    {
        conn.writer.error(id, -32000, &reason).await;
        return;
    }
    let default_cwd = conn
        .state()
        .session_cwd
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| conn.cwd.clone());
    let result = match conn
        .terminals
        .create(command, params, Some(&default_cwd), &conn.base_env)
        .await
    {
        Ok(result) => result,
        Err((code, message)) => {
            conn.writer.error(id, code, &message).await;
            return;
        }
    };
    let mut public_input = tool_input;
    public_input["env"] = mask_env(&public_input["env"]);
    events.push(AcpEvent::ToolCall(json!({
        "call_id": call,
        "tool_name": "run_terminal_command",
        "tool_input": public_input,
        "mcp_server": conn.cli_name,
        "pre_tool_checked": true,
    })));
    events.push(AcpEvent::ToolResult(json!({
        "call_id": call,
        "success": true,
        "result": result,
        "error": null,
    })));
    conn.writer.result(id, &result).await;
}

fn select_permission_option(options: &Value) -> Option<String> {
    let mut by_kind: Vec<(&str, &str)> = Vec::new();
    for option in options.as_array().into_iter().flatten() {
        if let (Some(option_id), Some(kind)) = (
            option.get("optionId").and_then(Value::as_str),
            option.get("kind").and_then(Value::as_str),
        ) && !by_kind.iter().any(|(seen, _)| *seen == kind)
        {
            by_kind.push((kind, option_id));
        }
    }
    ["allow_once", "allow_always"].iter().find_map(|wanted| {
        by_kind
            .iter()
            .find(|(kind, _)| kind == wanted)
            .map(|(_, option_id)| (*option_id).to_owned())
    })
}

fn permission_tool_details(params: &Map<String, Value>) -> (String, Value) {
    let Some(tool_call) = params.get("toolCall").and_then(Value::as_object) else {
        return ("acp_tool".into(), json!({}));
    };
    let tool_name = ["name", "title", "kind"]
        .iter()
        .find_map(|key| {
            tool_call
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })
        .unwrap_or("acp_tool")
        .to_owned();
    let raw_input = ["rawInput", "input", "arguments"]
        .iter()
        .find_map(|key| tool_call.get(*key));
    let tool_input = match raw_input {
        Some(Value::Object(input)) => Value::Object(input.clone()),
        _ => Value::Object(tool_call.clone()),
    };
    (tool_name, tool_input)
}

async fn permission(
    conn: &Connection,
    id: &Value,
    request: &Map<String, Value>,
    callback: Option<&PreToolCallback>,
) {
    let cancelled = json!({"outcome": {"outcome": "cancelled"}});
    let empty = Map::new();
    let params = params(request).unwrap_or(&empty);
    let Some(option_id) = select_permission_option(field(params, "options")) else {
        conn.writer.result(id, &cancelled).await;
        return;
    };
    let (tool_name, tool_input) = permission_tool_details(params);
    let tool_use_id = params
        .get("toolCall")
        .and_then(|call| call.get("toolCallId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    match gate(callback, &tool_name, &tool_input, tool_use_id).await {
        Gate::Allow(_) => {
            let selected = json!({"outcome": {"outcome": "selected", "optionId": option_id}});
            conn.writer.result(id, &selected).await;
        }
        Gate::Deny(reason) => {
            log::debug!(
                "{} ACP declined tool permission ({tool_name}): {reason}",
                conn.display_name
            );
            conn.writer.result(id, &cancelled).await;
        }
    }
}
