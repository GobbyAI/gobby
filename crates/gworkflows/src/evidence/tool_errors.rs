//! Open tool errors: the routed identity, exact target key and private error snippet of one
//! native tool outcome, and the public diagnostic that names a failure's class without its text.
//!
//! Ports src/gobby/hooks/tool_error_tracker.py:163-237 (target key, routed identity, wrapper
//! echo) and :378-396 (`track_tool_outcome`), the wrapper-echo skip of
//! src/gobby/hooks/event_handlers/_tool.py:345, and the exact-target lookup of
//! src/gobby/workflows/safe_evaluator.py:734-751. Digests, sanitizing, bounding, canonical JSON
//! and snippet extraction come from `gobby_core::tool_error_text`; stored-record normalization
//! comes from `gobby_sessions::open_tool_errors`.
//!
//! The identity and the error snippet are private session state: the identity is the dedup
//! key, and neither renders in `Debug`. [`PublicDiagnostic`] is the only public surface, and it
//! carries no input text.

use std::fmt;

use gobby_core::json::{Json, python_float_repr, quote};
use gobby_core::tool_error_text::{
    bounded_identity, canonical_json, digest, extract_edited_error_snippet,
};
use gobby_sessions::open_tool_errors::normalize_open_tool_error_records;
use serde_json::{Map, Value};

mod persistence;
pub use persistence::{
    track_executed_gateway_outcome, track_pre_dispatch_failure, track_tool_outcome,
};

/// The original gateway call's identity, shared by pre-dispatch and executed outcomes.
pub fn gateway_identity(
    server: &str,
    tool: &str,
    arguments: &Map<String, Value>,
) -> OpenToolErrorIdentity {
    OpenToolErrorIdentity {
        tool: bounded_identity(&format!("{server}/{tool}")),
        target: extract_target_key(
            &Map::from_iter([("tool_name".into(), Value::String(tool.to_owned()))]),
            arguments,
        ),
    }
}

/// tool_error_tracker.py:26, `_COMMAND_PREFIX_CHARS`.
const COMMAND_PREFIX_CHARS: usize = 80;

/// tool_error_tracker.py:27-34, `_WRAPPER_TOOL_NAMES`: the daemon's own proxy wrapper as each
/// CLI names it.
const WRAPPER_TOOL_NAMES: [&str; 4] = [
    "call_tool",
    "gobby.call_tool",
    "mcp_gobby_call_tool",
    "mcp__gobby__call_tool",
];

/// tool_error_tracker.py:35-45, `_EXECUTE_TOOL_NAMES`.
const EXECUTE_TOOL_NAMES: [&str; 7] = [
    "bash",
    "exec",
    "exec_command",
    "execute",
    "execute_command",
    "run_command",
    "shell",
];

/// tool_error_tracker.py:170: the daemon's paged skill-file read, keyed by its paging identity.
const SKILL_FILE_TOOL: &str = "get_skill_file";
/// tool_error_tracker.py:173.
const SKILL_FILE_IDENTITY_KEYS: [&str; 4] = ["name", "skill_id", "path", "cursor"];
/// tool_error_tracker.py:185.
const SINGLE_PATH_KEYS: [&str; 3] = ["file_path", "path", "target_file"];
/// tool_error_tracker.py:191.
const PATH_LIST_KEYS: [&str; 2] = ["file_paths", "paths"];
/// tool_error_tracker.py:206.
const COMMAND_KEYS: [&str; 3] = ["command", "cmd", "script"];
/// tool_error_tracker.py:273: the result fields in the order the snippet search visits them.
const RESULT_KEYS: [&str; 3] = ["tool_output", "tool_response", "tool_result"];
/// tool_error_tracker.py:248: the error fields in the order the snippet search visits them.
const ERROR_KEYS: [&str; 2] = ["error", "errors"];

/// The fixed public diagnostic of a structured or opaque tool failure.
const PUBLIC_MESSAGE: &str = "unknown tool failure";
const PUBLIC_REASON: &str = "tool_failure";
const PUBLIC_CLASS: &str = "tool_error";

/// One open-tool-error identity: the bounded routed tool and its exact target key. It is the
/// private dedup key; its `Debug` form redacts both fields, since a target can quote a command.
#[derive(Clone, PartialEq, Eq)]
pub struct OpenToolErrorIdentity {
    /// The bounded tool identity, `server/tool` for a routed MCP call.
    pub tool: String,
    /// The exact-match target key (`extract_target_key`).
    pub target: String,
}

impl fmt::Debug for OpenToolErrorIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OpenToolErrorIdentity(<redacted>)")
    }
}

/// The sanitized error snippet a failure stores privately. Its `Debug` form is redacted, and
/// only [`ErrorSnippet::expose`] yields the text, for the private session-state writer.
#[derive(Clone, PartialEq, Eq)]
pub struct ErrorSnippet(String);

impl ErrorSnippet {
    /// The snippet text, for the private `open_tool_errors` writer only. Never place it in a
    /// public diagnostic, log line or error message.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ErrorSnippet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ErrorSnippet(<redacted>)")
    }
}

/// The public diagnostic of one observed outcome: empty, or the fixed tool-failure class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicDiagnostic {
    /// No public diagnostic: serializes to `""`.
    Empty,
    /// A structured or opaque failure: the fixed message, reason and class alone. Nothing the
    /// tool result supplies crosses, its `task_id` included: that is unauthenticated input.
    ToolFailure,
}

impl PublicDiagnostic {
    /// `""`, or `{"message", "reason", "class"}`.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Empty => Value::String(String::new()),
            Self::ToolFailure => {
                let mut fields = Map::new();
                fields.insert("message".to_string(), Value::from(PUBLIC_MESSAGE));
                fields.insert("reason".to_string(), Value::from(PUBLIC_REASON));
                fields.insert("class".to_string(), Value::from(PUBLIC_CLASS));
                Value::Object(fields)
            }
        }
    }
}

/// What one native after-tool event means for the session's open tool errors
/// (tool_error_tracker.py:378-396 behind the _tool.py:345 wrapper-echo skip).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolFailureObservation {
    /// The CLI echoed the public proxy wrapper; the proxy tracks the routed call itself, so
    /// nothing is recorded or resolved.
    WrapperEcho,
    /// A failure (`is_failure` is exactly `true`): upsert this identity with the snippet.
    Failed {
        identity: OpenToolErrorIdentity,
        error: ErrorSnippet,
        public_diagnostics: PublicDiagnostic,
    },
    /// Any other outcome: resolve this identity's open errors.
    Succeeded { identity: OpenToolErrorIdentity },
}

impl ToolFailureObservation {
    /// The identity to upsert or resolve; `None` for a wrapper echo.
    pub fn identity(&self) -> Option<&OpenToolErrorIdentity> {
        match self {
            Self::WrapperEcho => None,
            Self::Failed { identity, .. } | Self::Succeeded { identity } => Some(identity),
        }
    }

    /// Whether the event echoed the public proxy wrapper.
    pub fn is_wrapper_echo(&self) -> bool {
        matches!(self, Self::WrapperEcho)
    }

    /// The public diagnostic; [`PublicDiagnostic::Empty`] unless the outcome failed.
    pub fn public_diagnostics(&self) -> PublicDiagnostic {
        match self {
            Self::Failed {
                public_diagnostics, ..
            } => public_diagnostics.clone(),
            Self::WrapperEcho | Self::Succeeded { .. } => PublicDiagnostic::Empty,
        }
    }
}

/// Observe one native after-tool event (`tool_name`, `mcp_server`, `mcp_tool`, `tool_input`,
/// a result field such as `tool_result`, and `is_failure`). Pure: no I/O.
///
/// tool_error_tracker.py:378-396 with `event.data` as every field but `is_failure`, which
/// Python carries in `event.metadata`.
pub fn observe_tool_failure(event: &Value) -> ToolFailureObservation {
    let empty = Map::new();
    let data = event.as_object().unwrap_or(&empty);
    if is_wrapper_echo(data) {
        return ToolFailureObservation::WrapperEcho;
    }
    let (tool, arguments) = normalize_tool_identity(data);
    let identity = OpenToolErrorIdentity {
        tool: bounded_identity(&tool),
        target: extract_target_key(data, &arguments),
    };
    if data.get("is_failure") != Some(&Value::Bool(true)) {
        return ToolFailureObservation::Succeeded { identity };
    }
    let snippet_source: Map<String, Value> = data
        .iter()
        .filter(|(key, _)| key.as_str() != "is_failure")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let snippet_json = Json::from(&Value::Object(snippet_source));
    let input = data.get("tool_input");
    let tokens = [input, input.and_then(|input| input.get("arguments"))].map(|arguments| {
        arguments
            .and_then(Value::as_object)
            .and_then(token_argument)
    });
    let error = ErrorSnippet(extract_edited_error_snippet(&snippet_json, |text| {
        redact_tokens(&text, tokens)
    }));
    ToolFailureObservation::Failed {
        identity,
        error,
        public_diagnostics: public_diagnostic(data),
    }
}

/// The value of a call's `token` argument.
pub fn token_argument(arguments: &Map<String, Value>) -> Option<&str> {
    arguments.get("token")?.as_str()
}

/// `text` with `[REDACTED]` for every `tokens` value, plain or escaped as JSON once or twice.
/// Overlapping values become one mark, so no part of either stays.
pub fn redact_tokens<'a>(text: &str, tokens: impl IntoIterator<Item = Option<&'a str>>) -> String {
    let forms: Vec<String> = tokens
        .into_iter()
        .flatten()
        .filter(|token| !token.is_empty())
        .flat_map(|token| {
            let escape = |text: &str| {
                let quoted = quote(text, false);
                quoted[1..quoted.len() - 1].to_owned()
            };
            let once = escape(token);
            let twice = escape(&once);
            [token.to_owned(), once, twice]
        })
        .collect();
    let mut kept = String::with_capacity(text.len());
    let mut redacted_to = 0;
    for (start, character) in text.char_indices() {
        let longest = forms
            .iter()
            .filter(|form| text[start..].starts_with(form.as_str()))
            .map(String::len)
            .max();
        if let Some(length) = longest {
            if start >= redacted_to {
                kept.push_str("[REDACTED]");
            }
            redacted_to = redacted_to.max(start + length);
        }
        if start >= redacted_to {
            kept.push(character);
        }
    }
    kept
}

/// tool_error_tracker.py:234-237, `is_wrapper_echo_event`.
pub fn is_wrapper_echo(data: &Map<String, Value>) -> bool {
    lowered_name(data.get("tool_name"))
        .is_some_and(|name| WRAPPER_TOOL_NAMES.contains(&name.as_str()))
}

/// tool_error_tracker.py:219-231, `normalize_tool_identity`: the routed `server/tool` and its
/// unwrapped `arguments` when both MCP fields are strings, else the native name (or
/// `unknown`) and the whole `tool_input` mapping.
pub fn normalize_tool_identity(data: &Map<String, Value>) -> (String, Map<String, Value>) {
    let input = data.get("tool_input").and_then(Value::as_object);
    if let (Some(Value::String(server)), Some(Value::String(tool))) =
        (data.get("mcp_server"), data.get("mcp_tool"))
    {
        let arguments = input
            .and_then(|mapping| mapping.get("arguments"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        return (format!("{server}/{tool}"), arguments);
    }
    let tool = data
        .get("tool_name")
        .filter(|value| python_truthy(value))
        .map_or_else(|| "unknown".to_string(), python_str);
    (tool, input.cloned().unwrap_or_default())
}

/// tool_error_tracker.py:167-216, `extract_target_key`: one bounded, exact-match target
/// identity. Paths win (canonical, then single, then list; sorted, readable as
/// `first+N#digest`), then an execute command (`prefix#digest`), then `args:digest`.
pub fn extract_target_key(data: &Map<String, Value>, arguments: &Map<String, Value>) -> String {
    let routed = data
        .get("mcp_tool")
        .filter(|value| python_truthy(value))
        .or_else(|| data.get("tool_name"));
    if lowered_name(routed).as_deref() == Some(SKILL_FILE_TOOL) {
        let identity: Map<String, Value> = SKILL_FILE_IDENTITY_KEYS
            .iter()
            .filter_map(|key| {
                arguments
                    .get(*key)
                    .map(|value| ((*key).to_string(), value.clone()))
            })
            .collect();
        return args_target(&Value::Object(identity));
    }

    let mut paths = data
        .get("canonical_file_paths")
        .map(sorted_strings)
        .unwrap_or_default();
    if paths.is_empty() {
        paths = SINGLE_PATH_KEYS
            .iter()
            .find_map(|key| {
                arguments
                    .get(*key)
                    .and_then(Value::as_str)
                    .filter(|path| !path.is_empty())
            })
            .map(|path| vec![path.to_string()])
            .unwrap_or_default();
    }
    if paths.is_empty() {
        paths = PATH_LIST_KEYS
            .iter()
            .map(|key| arguments.get(*key).map(sorted_strings).unwrap_or_default())
            .find(|found| !found.is_empty())
            .unwrap_or_default();
    }
    if let Some((first, rest)) = paths.split_first() {
        let readable = if rest.is_empty() {
            first.clone()
        } else {
            format!("{first}+{}", rest.len())
        };
        let basis = canonical_json(&Json::Array(
            paths.iter().map(|path| Json::Str(path.clone())).collect(),
        ));
        return composed_target(&readable, &basis);
    }

    let tool_name = lowered_name(data.get("tool_name"));
    let canonical_kind = lowered_name(data.get("canonical_tool_kind"));
    let command = COMMAND_KEYS
        .iter()
        .find_map(|key| arguments.get(*key).and_then(Value::as_str));
    if let Some(command) = command {
        let executes = canonical_kind.as_deref() == Some("execute")
            || tool_name
                .as_deref()
                .is_some_and(|name| EXECUTE_TOOL_NAMES.contains(&name));
        if executes {
            let prefix: String = command.chars().take(COMMAND_PREFIX_CHARS).collect();
            return composed_target(&prefix, command);
        }
    }

    args_target(&Value::Object(arguments.clone()))
}

/// safe_evaluator.py:734-751, `_has_open_tool_error`: whether the stored records hold an open
/// error for exactly this tool and the target key its arguments produce. The target is keyed
/// by the name after the tool's last `/`, as Python's `rpartition("/")[2] or tool`.
pub fn has_open_tool_error(
    raw_records: &Value,
    tool: &str,
    arguments: &Map<String, Value>,
) -> bool {
    let routed = tool
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(tool);
    let mut data = Map::new();
    data.insert("tool_name".to_string(), Value::from(routed));
    let target = extract_target_key(&data, arguments);
    normalize_open_tool_error_records(raw_records)
        .iter()
        .any(|record| record.tool == tool && record.target_key == target)
}

/// tool_error_tracker.py:163-164, `_composed_target`.
fn composed_target(readable: &str, digest_basis: &str) -> String {
    bounded_identity(&format!("{readable}#{}", digest(digest_basis)))
}

/// tool_error_tracker.py:176 and :216: `args:` and the digest of the canonical JSON.
fn args_target(value: &Value) -> String {
    format!("args:{}", digest(&canonical_json(&Json::from(value))))
}

/// The string members of a JSON array, sorted by code point (Python's `sorted` on `str`);
/// any other value has none.
fn sorted_strings(value: &Value) -> Vec<String> {
    let Value::Array(items) = value else {
        return Vec::new();
    };
    let mut strings: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    strings.sort();
    strings
}

/// Python `str(value).lower()` where only a string can equal the names it is compared with:
/// a string lowercases, anything else is `None` (its `str` form matches no name).
fn lowered_name(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_lowercase)
}

/// Python truthiness of a JSON value.
fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|float| float != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(entries) => !entries.is_empty(),
    }
}

/// Python `str` of a scalar JSON value. Arrays and objects render as compact JSON, which
/// differs from Python's `repr` quoting; only a non-string `tool_name` reaches this.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => match number.as_f64() {
            Some(float) if number.is_f64() => python_float_repr(float),
            _ => number.to_string(),
        },
        other => other.to_string(),
    }
}

/// The public diagnostic of a failure. A result whose error is one flat, nonempty string (a
/// bare string result, or a first `error`/`errors` field holding one) gets none: the CLI
/// already shows that text to its own agent and the private record keeps it. Any structured
/// or absent error gets the fixed class, never its text, and no field of the result crosses.
/// A later consumer that needs a task reference takes it from authenticated session state.
///
/// No Python source defines this rule: the tracker stores the snippet and returns nothing
/// public. The shape is inferred from the RULE-1H reds (rule_1h_evidence.rs,
/// `public_tool_error_omits_raw_credential_text` and `open_tool_errors_match_python`) and
/// reviewed under D106.
fn public_diagnostic(data: &Map<String, Value>) -> PublicDiagnostic {
    let result = RESULT_KEYS
        .iter()
        .find_map(|key| data.get(*key).filter(|value| !value.is_null()));
    if result.is_some_and(carries_flat_error) {
        return PublicDiagnostic::Empty;
    }
    PublicDiagnostic::ToolFailure
}

/// Whether the result's error is a flat nonempty string, visiting `error` then `errors` as
/// tool_error_tracker.py:248-259 does; a mapping error first is structured.
fn carries_flat_error(result: &Value) -> bool {
    match result {
        Value::String(text) => !text.is_empty(),
        Value::Object(entries) => {
            for key in ERROR_KEYS {
                match entries.get(key) {
                    Some(Value::String(text)) if !text.is_empty() => return true,
                    Some(Value::Object(_)) => return false,
                    _ => {}
                }
            }
            false
        }
        _ => false,
    }
}
