//! Provider-to-client requests (`acp_client_requests.py`). gcore denies unless the
//! callback explicitly allows.

use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::content::{field, normalize_acp_tool_name, py_str, truthy};
use super::diagnostics::REDACTED;
use super::filesystem::{FsError, Root, read_text_file, write_text_file};
use super::protocol::Connection;
use super::session::SessionState;
use super::{AcpEvent, PermissionRequest, PreToolCallback, PreToolDecision, PreToolRequest};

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
        permission: None,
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
            tracing::warn!("ACP pre-tool callback failed");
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
    /// The scope of the request, as pinned when it arrived.
    roots: Vec<Root>,
    cwd: Option<Root>,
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
        let written =
            blocking(move || write_text_file(&target, &roots, cwd.as_ref(), &content)).await;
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
    if conn.cli_name == "agy" && (method.starts_with("fs/") || method.starts_with("terminal/")) {
        conn.writer
            .error(
                &id,
                -32601,
                "AGY ACP tool requests require scoped permissions",
            )
            .await;
        return (Vec::new(), None);
    }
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

/// The request-time scope: the pinned caller roots and accepted additional directories,
/// and the pinned session cwd. It does no filesystem I/O, because it runs under the
/// session-state lock on the async worker.
fn session_scope(conn: &Connection, state: &SessionState) -> (Vec<Root>, Option<Root>) {
    let roots = conn
        .caller_roots
        .iter()
        .chain(&state.additional_roots)
        .cloned()
        .collect();
    let cwd = if state.session_cwd.is_some() {
        &state.cwd_root
    } else {
        &conn.cwd_root
    };
    (roots, cwd.clone())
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
        let read =
            blocking(move || read_text_file(&path, &roots, cwd.as_ref(), &line, &limit)).await;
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

fn select_permission_option(options: &Value) -> Option<&str> {
    options.as_array()?.iter().find_map(|option| {
        if option.get("kind")?.as_str()? != "allow_once" {
            return None;
        }
        option.get("optionId")?.as_str()
    })
}

pub(crate) async fn write_permission_outcome(
    conn: &Connection,
    id: &Value,
    option_id: Option<&str>,
) {
    let outcome = match option_id {
        Some(option_id) => json!({"outcome": "selected", "optionId": option_id}),
        None => json!({"outcome": "cancelled"}),
    };
    conn.writer.result(id, &json!({"outcome": outcome})).await;
}

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

fn scoped_permission_tool(
    params: &Map<String, Value>,
    prompt_session_id: &str,
    agy: bool,
) -> Option<PreToolRequest> {
    let provider_session_id = nonblank(params.get("sessionId")?)?;
    // ACP supplies a session ID, not a prompt ID. A delayed request on the same
    // session can first appear in the next prompt and must be gated again there.
    if provider_session_id != prompt_session_id {
        return None;
    }
    let tool_call = params.get("toolCall")?;
    let tool_use_id = nonblank(tool_call.get("toolCallId")?)?;
    let kind = tool_call.get("kind").and_then(Value::as_str);
    let mut inputs = ["rawInput", "input", "arguments"]
        .into_iter()
        .filter_map(|key| tool_call.get(key));
    let tool_input = inputs.next()?;
    let input = tool_input.as_object()?;
    if inputs.any(|other| other != tool_input) {
        return None;
    }
    if agy {
        if tool_call.get("rawInput") != Some(tool_input)
            || tool_call.get("args").is_some_and(|args| args != tool_input)
        {
            return None;
        }
        let (tool_name, normalized) = tool_call
            .get("name")
            .and_then(nonblank)
            .and_then(|name| super::normalize_agy_acp_tool(name, kind, input))
            .or_else(|| {
                tracing::warn!(target: "gobby.acp", fields = ?input.keys().collect::<Vec<_>>(),
                    "AGY sent an unsupported permission shape");
                None
            })?;
        return Some(PreToolRequest {
            tool_name: tool_name.into(),
            tool_input: Value::Object(normalized),
            tool_use_id: Some(tool_use_id.into()),
            permission: Some(PermissionRequest {
                tool_call: tool_call.clone(),
                provider_session_id: provider_session_id.into(),
                prompt_session_id: prompt_session_id.into(),
            }),
        });
    }
    let tool_name = match tool_call.get("name") {
        Some(name) => nonblank(name)?.trim(),
        None if kind == Some("execute") && tool_call.get("rawInput").is_some() => "Bash",
        None => return None,
    };
    let canonical = normalize_acp_tool_name(tool_name);
    let read_only = matches!(canonical, "Read" | "Glob" | "Grep" | "Ls" | "Fetch");
    if (kind == Some("execute") && canonical != "Bash")
        || (read_only
            && (input.contains_key("command") || matches!(kind, Some("edit" | "delete" | "move"))))
    {
        return None;
    }
    if canonical == "Bash" {
        nonblank(input.get("command")?)?;
    }
    Some(PreToolRequest {
        tool_name: tool_name.into(),
        tool_input: tool_input.clone(),
        tool_use_id: Some(tool_use_id.into()),
        permission: Some(PermissionRequest {
            tool_call: tool_call.clone(),
            provider_session_id: provider_session_id.into(),
            prompt_session_id: prompt_session_id.into(),
        }),
    })
}

pub(crate) async fn scoped_permission_option<'a>(
    conn: &Connection,
    request: &'a Map<String, Value>,
    callback: Option<&PreToolCallback>,
    prompt_session_id: &str,
    cancelled: &mut tokio::sync::watch::Receiver<bool>,
) -> Option<&'a str> {
    let callback = callback?;
    let params = params(request)?;
    let options = params.get("options")?;
    let option_id = select_permission_option(options)?;
    if option_id.trim().is_empty()
        || options
            .as_array()?
            .iter()
            .filter(|option| option.get("optionId").and_then(Value::as_str) == Some(option_id))
            .count()
            != 1
    {
        return None;
    }
    let agy = conn.cli_name == "agy";
    let tool = scoped_permission_tool(params, prompt_session_id, agy)?;
    tokio::select! {
        biased;
        _ = cancelled.wait_for(|cancelled| *cancelled) => None,
        result = tokio::time::timeout(conn.prompt_timeout, async { callback(tool).await }) => {
            match result {
                Ok(Ok(Some(PreToolDecision::Allow { .. }))) => Some(option_id),
                Ok(Ok(Some(PreToolDecision::Deny { .. }))) if agy => agy_reject_option(options),
                _ => None,
            }
        }
    }
}

fn agy_reject_option(options: &Value) -> Option<&str> {
    let options = options.as_array()?;
    let mut rejects = options
        .iter()
        .filter(|option| option["kind"] == "reject_once");
    let id = nonblank(rejects.next()?.get("optionId")?)?;
    (rejects.next().is_none()
        && options
            .iter()
            .filter(|option| option["optionId"] == id)
            .count()
            == 1)
        .then_some(id)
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
    let empty = Map::new();
    let params = params(request).unwrap_or(&empty);
    let Some(option_id) = select_permission_option(field(params, "options")) else {
        write_permission_outcome(conn, id, None).await;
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
            write_permission_outcome(conn, id, Some(option_id)).await;
        }
        Gate::Deny(_) => {
            tracing::debug!(target: "gobby.acp", "ACP declined tool permission");
            write_permission_outcome(conn, id, None).await;
        }
    }
}
