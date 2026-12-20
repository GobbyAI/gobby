//! The caller doors that write session variables native hook ingress depends on, the gate
//! that admits native hook ingress only while every one of them is served natively, and
//! the closure that keeps a call naming a closed tool from being relayed while its door is
//! Native.

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Response, StatusCode};
use gobby_core::bootstrap::RouteBackend;
use serde_json::{Value, json};

use super::call_tool::{failure, shape};
use super::intercept::sse;
use super::routing::{Backend, BackendTable};
use super::runtime::NativeRuntime;
use super::session::SESSION_HEADER;

/// One caller door that writes session variables a native hook reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Door {
    /// `POST /api/sessions/{id}/variables/set`, served by the sessions family.
    HttpSetVariable,
    /// `gobby:set_variable`.
    GobbySetVariable,
    /// `gobby-workflows:set_variable`.
    WorkflowsSetVariable,
    /// `gobby-agents:apply_persona`.
    ApplyPersona,
    /// `gobby-agents:apply_agent_definition`.
    ApplyAgentDefinition,
    /// `gobby-sessions:hold_session_claims`.
    HoldSessionClaims,
    /// `POST /api/sessions/{id}/dirty-path-approvals`, served by the sessions family.
    DirtyPathApprovals,
}

impl Door {
    /// Every door, in the order a refusal names them.
    pub const ALL: [Self; 7] = [
        Self::HttpSetVariable,
        Self::GobbySetVariable,
        Self::WorkflowsSetVariable,
        Self::ApplyPersona,
        Self::ApplyAgentDefinition,
        Self::HoldSessionClaims,
        Self::DirtyPathApprovals,
    ];

    /// The MCP `server:tool` the door is, or none for a sessions-family route.
    pub const fn tool(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::HttpSetVariable | Self::DirtyPathApprovals => None,
            Self::GobbySetVariable => Some(("gobby", "set_variable")),
            Self::WorkflowsSetVariable => Some(("gobby-workflows", "set_variable")),
            Self::ApplyPersona => Some(("gobby-agents", "apply_persona")),
            Self::ApplyAgentDefinition => Some(("gobby-agents", "apply_agent_definition")),
            Self::HoldSessionClaims => Some(("gobby-sessions", "hold_session_claims")),
        }
    }
}

/// Why native hook ingress is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoorRefusal {
    /// These doors, in [`Door::ALL`] order, are not served natively.
    NotNative(Vec<Door>),
    /// A door is Native while the native tools, the session table or the cancel registry
    /// is unbound.
    Unwired,
}

/// Which of the listener's native parts besides its tools are bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wiring {
    pub sessions: bool,
    pub cancel: bool,
}

/// Whether native hook ingress may be switched on, given the sessions family's backend,
/// the native tools' backend table (none while the tools are unbound) and `wiring`.
pub fn admits(
    sessions: RouteBackend,
    table: Option<&BackendTable>,
    wiring: Wiring,
) -> Result<(), DoorRefusal> {
    // Compare is not Native: only a door served natively counts.
    let native = |door: Door| match door.tool() {
        None => sessions == RouteBackend::Native,
        Some((server, tool)) => {
            table.is_some_and(|table| table.backend(server, tool) == Backend::Native)
        }
    };
    let bound = table.is_some() && wiring.sessions && wiring.cancel;
    if !bound && Door::ALL.into_iter().any(native) {
        return Err(DoorRefusal::Unwired);
    }
    let refused: Vec<Door> = Door::ALL
        .into_iter()
        .filter(|&door| !native(door))
        .collect();
    if refused.is_empty() {
        Ok(())
    } else {
        Err(DoorRefusal::NotNative(refused))
    }
}

/// [`admits`] over the parts `runtime` bound.
pub fn admits_native_hook_ingress(
    sessions: RouteBackend,
    runtime: &NativeRuntime,
) -> Result<(), DoorRefusal> {
    admits(
        sessions,
        runtime.tools().map(|tools| tools.table()),
        Wiring {
            sessions: runtime.sessions().is_some(),
            cancel: runtime.cancel().is_some(),
        },
    )
}

/// The tools a door closes, each with the doors that serve it: while one of those doors is
/// Native, a call naming the tool is served natively or refused, never relayed. The tool
/// name alone decides; the server a call names does not.
const CLOSED_TOOLS: [(&str, &[Door]); 3] = [
    (
        "set_variable",
        &[Door::GobbySetVariable, Door::WorkflowsSetVariable],
    ),
    ("apply_persona", &[Door::ApplyPersona]),
    ("apply_agent_definition", &[Door::ApplyAgentDefinition]),
];

/// The closed tools with a door Native in `table`.
pub(super) fn closed_tools(table: &BackendTable) -> Vec<&'static str> {
    CLOSED_TOOLS
        .iter()
        .filter(|(_, doors)| {
            doors.iter().any(|door| {
                door.tool()
                    .is_some_and(|(server, tool)| table.backend(server, tool) == Backend::Native)
            })
        })
        .map(|(tool, _)| *tool)
        .collect()
}

/// The closed tool among `closed` that the `/mcp` request `body` names, with the request's
/// id, when the body is a `tools/call` naming it in any reading Python's `call_tool` could
/// take: the direct name, or for `call_tool` the wrapper's `tool_name`, the nested route's
/// `tool_name`, or the `tool_name` of nested arguments written as text. The body is read
/// as Python's `json` reads it and past that, so a value serde_json refuses (`NaN`, a
/// lone surrogate, deep nesting) hides no name. `None` for a body naming none, or with no
/// id to answer.
pub(super) fn closed_call(closed: &[&'static str], body: &[u8]) -> Option<(&'static str, Value)> {
    if closed.is_empty() {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let strings = |text: &str, path: &[&str]| -> Vec<String> {
        values_at(text, path)
            .into_iter()
            .filter_map(decode)
            .collect()
    };
    if !strings(text, &["method"])
        .iter()
        .any(|method| method == "tools/call")
    {
        return None;
    }
    let mut named = strings(text, &["params", "name"]);
    if named.iter().any(|name| name == "call_tool") {
        named.extend(strings(text, &["params", "arguments", "tool_name"]));
        named.extend(strings(
            text,
            &["params", "arguments", "arguments", "tool_name"],
        ));
        for inner in strings(text, &["params", "arguments", "arguments"]) {
            named.extend(strings(&inner, &["tool_name"]));
        }
    }
    let tool = named
        .iter()
        .find_map(|name| closed.iter().find(|tool| **tool == name.as_str()).copied())?;
    let id = serde_json::from_str(values_at(text, &["id"]).last()?).ok()?;
    Some((tool, id))
}

/// The answer refusing a call to closed `tool`: the same body whether or not the request's
/// MCP session (`session`) is held, and nothing else written.
pub(super) fn refusal(id: &Value, session: Option<&str>, tool: &str) -> Response<Body> {
    let result = shape(
        failure(format!(
            "{tool} is native and this call cannot be served natively"
        )),
        None,
    );
    let mut response = sse(
        id,
        session.unwrap_or_default(),
        json!({"content": result.0, "isError": result.1}),
    );
    if session.is_none() {
        response.headers_mut().remove(SESSION_HEADER);
    }
    response
}

/// Python SDK's answer to a body that is not UTF-8, which its JSON parse refuses before any
/// tool (`streamable_http.py`, the `pydantic_core.from_json` parse): HTTP 400 carrying the
/// request's MCP session (`session`), with a JSON-RPC parse error and a null id. `None`
/// for a UTF-8 body.
pub(super) fn not_utf8(body: &[u8], session: Option<&str>) -> Option<Response<Body>> {
    std::str::from_utf8(body).err()?;
    // serde_json validates every string it reads, so a body that is not UTF-8 never parses.
    let error = serde_json::from_slice::<Value>(body).err()?;
    let message = Value::String(format!("Parse error: {error}"));
    let mut response = Response::new(Body::from(format!(
        r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-32700,"message":{message}}}}}"#
    )));
    *response.status_mut() = StatusCode::BAD_REQUEST;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(session) = session.and_then(|session| HeaderValue::from_str(session).ok()) {
        headers.insert(SESSION_HEADER, session);
    }
    Some(response)
}

/// The raw text of each value at `path` in the JSON object text `text`, in document order.
/// Only objects along `path` are entered, so the reading recurses no deeper than `path`;
/// any other value is skipped by its brackets. Malformed text ends the reading with the
/// values found before it.
fn values_at<'t>(text: &'t str, path: &[&str]) -> Vec<&'t str> {
    let mut found = Vec::new();
    members(text, skip_space(text.as_bytes(), 0), path, &mut found);
    found
}

/// Reads the object starting at `at`, recording the values at `path` beneath it. Its end,
/// or `None` when it is malformed.
fn members<'t>(text: &'t str, at: usize, path: &[&str], found: &mut Vec<&'t str>) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(at) != Some(&b'{') {
        return None;
    }
    let mut at = skip_space(bytes, at + 1);
    if bytes.get(at) == Some(&b'}') {
        return Some(at + 1);
    }
    loop {
        let key_end = string_end(bytes, at)?;
        let key = &text[at..key_end];
        at = skip_space(bytes, key_end);
        if bytes.get(at) != Some(&b':') {
            return None;
        }
        at = skip_space(bytes, at + 1);
        let value_end = value_end(bytes, at)?;
        if let Some((name, rest)) = path.split_first()
            && decode(key).as_deref() == Some(*name)
        {
            if rest.is_empty() {
                found.push(&text[at..value_end]);
            } else {
                members(text, at, rest, found);
            }
        }
        at = skip_space(bytes, value_end);
        match bytes.get(at) {
            Some(b',') => at = skip_space(bytes, at + 1),
            Some(b'}') => return Some(at + 1),
            _ => return None,
        }
    }
}

fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while bytes
        .get(at)
        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
    {
        at += 1;
    }
    at
}

/// The end of the string starting at `at`.
fn string_end(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at) != Some(&b'"') {
        return None;
    }
    let mut at = at + 1;
    loop {
        match bytes.get(at)? {
            b'\\' => at += 2,
            b'"' => return Some(at + 1),
            _ => at += 1,
        }
    }
}

/// The end of the value starting at `at`: a string, an object or array by its brackets,
/// or a bare literal (`NaN` and `Infinity` included) up to the next delimiter.
fn value_end(bytes: &[u8], at: usize) -> Option<usize> {
    match bytes.get(at)? {
        b'"' => string_end(bytes, at),
        b'{' | b'[' => {
            let (mut depth, mut at) = (0usize, at);
            loop {
                match bytes.get(at)? {
                    b'"' => {
                        at = string_end(bytes, at)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(at + 1);
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
        }
        _ => {
            let end = (at..bytes.len())
                .find(|&end| {
                    matches!(
                        bytes[end],
                        b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'
                    )
                })
                .unwrap_or(bytes.len());
            (end > at).then_some(end)
        }
    }
}

/// The text of the JSON string `raw` as Python decodes it, with a lone surrogate read as
/// U+FFFD (no closed tool's name holds one). `None` when `raw` is not a string.
fn decode(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut text = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    let mut pending: Option<u32> = None;
    let flush = |text: &mut String, pending: &mut Option<u32>| {
        if pending.take().is_some() {
            text.push(char::REPLACEMENT_CHARACTER);
        }
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            flush(&mut text, &mut pending);
            text.push(c);
            continue;
        }
        let escaped = match chars.next()? {
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                let unit = u32::from_str_radix(&hex, 16)
                    .ok()
                    .filter(|_| hex.len() == 4)?;
                match (pending.take(), unit) {
                    (Some(high), 0xDC00..=0xDFFF) => {
                        char::from_u32(0x10000 + ((high - 0xD800) << 10) + (unit - 0xDC00))
                    }
                    (high, 0xD800..=0xDBFF) => {
                        if high.is_some() {
                            text.push(char::REPLACEMENT_CHARACTER);
                        }
                        pending = Some(unit);
                        continue;
                    }
                    (high, _) => {
                        if high.is_some() {
                            text.push(char::REPLACEMENT_CHARACTER);
                        }
                        Some(char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER))
                    }
                }
            }
            other => {
                flush(&mut text, &mut pending);
                Some(match other {
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    other => other,
                })
            }
        };
        text.push(escaped?);
    }
    flush(&mut text, &mut pending);
    Some(text)
}
