//! The `call_tool` meta-tool as Python's `/mcp` serves it: the wrapper's argument reading,
//! the client guard of the wait and long-running tools, and the answer shapes.
//!
//! The wrapper is read as Python's MCP server hands it to `call_tool`: the SDK's pre-parse
//! of JSON strings, the parameter types, then the wrapper's canonicalization. Wherever only
//! Python's own readers can settle the arguments (a string that is not a JSON object, which
//! Python decodes further or passes raw to the target, a value the parameter types
//! refuse, or a JSON-object string writing an integer serde_json holds only as a float),
//! the read gives nothing and the call relays.
//!
//! The wait tools, the long-running tools and the wrapper's timeouts come from the wrapper
//! contract gmcp shares with Python.

use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::py_text::{decimal_digit, repr, writes_an_integer_held_as_float};

/// The wrapper contract gmcp and Python share.
const WRAPPER_CONTRACT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gmcp/contracts/mcp_wrapper.v1.json"
));

/// The wrapper contract's guard settings.
#[derive(Deserialize)]
struct Contract {
    wait_tool_names: Vec<String>,
    wait_tool_timeout_seconds: f64,
    extended_timeout_tool_names: Vec<String>,
    extended_tool_timeout_seconds: f64,
    http_timeout_buffer_seconds: f64,
    wrapper_grace_seconds: f64,
}

fn contract() -> &'static Contract {
    static CONTRACT: OnceLock<Contract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(WRAPPER_CONTRACT).expect("the bundled wrapper contract parses")
    })
}

/// The two spellings of the target arguments inside a nested wrapper payload.
const ARGUMENT_FIELDS: [&str; 2] = ["arguments", "args"];

/// The wrapper fields stripped from a nested payload that carried the route.
const WRAPPER_FIELDS: [&str; 3] = ["server_name", "tool_name", "project_id"];

/// One `call_tool` as the wrapper reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct WrapperRead {
    pub server: String,
    pub tool: String,
    /// The target arguments, or the wrapper's refusal of them.
    pub arguments: Result<Map<String, Value>, String>,
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    pub intent: Option<String>,
}

/// One `call_tool` parameter after the SDK's pre-parse and type check.
enum Param {
    Absent,
    Text(String),
    Object(Map<String, Value>),
}

/// Reads parameter `name` as the SDK hands it to `call_tool`: a string that parses as JSON
/// null is absent, and one that parses as an object is that object. `None` when the SDK
/// would refuse the value: an object or list for a text parameter, or another kind; and
/// when the object's text writes an integer Python's parser keeps exact and serde_json
/// does not, so only Python can read it.
fn param(arguments: &Map<String, Value>, name: &str) -> Option<Param> {
    let object_allowed = name == "arguments";
    match arguments.get(name) {
        None | Some(Value::Null) => Some(Param::Absent),
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Null) => Some(Param::Absent),
            Ok(Value::Object(_))
                if object_allowed && writes_an_integer_held_as_float(text.as_bytes()) =>
            {
                None
            }
            Ok(Value::Object(map)) if object_allowed => Some(Param::Object(map)),
            Ok(Value::Object(_) | Value::Array(_)) => None,
            Err(_) if !object_allowed && text.trim_start().starts_with(['[', '{']) => None,
            _ => Some(Param::Text(text.clone())),
        },
        Some(Value::Object(map)) if object_allowed => Some(Param::Object(map.clone())),
        Some(_) => None,
    }
}

/// Reads text parameter `name` as the SDK hands it to a meta-tool: `Some(None)` when it is
/// absent, `None` when the SDK would refuse the value.
pub(crate) fn text_param(arguments: &Map<String, Value>, name: &str) -> Option<Option<String>> {
    match param(arguments, name)? {
        Param::Absent => Some(None),
        Param::Text(text) => Some(Some(text)),
        Param::Object(_) => None,
    }
}

/// A non-empty string.
fn non_empty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// The wrapper's reading of a `call_tool`'s parameters, or `None` when the call must relay.
/// A top-level `args` is not a `call_tool` parameter, so it is never read.
pub fn read_wrapper(parameters: &Map<String, Value>) -> Option<WrapperRead> {
    let server_name = text_param(parameters, "server_name")?;
    let tool_name = text_param(parameters, "tool_name")?;
    let session_id = text_param(parameters, "session_id")?;
    let project_id = text_param(parameters, "project_id")?;
    let intent = text_param(parameters, "intent")?;
    let effective = match param(parameters, "arguments")? {
        Param::Absent => None,
        Param::Object(map) => Some(map),
        // A string that is not a JSON object: Python decodes it further, or passes it raw.
        Param::Text(_) => return None,
    };
    let top = |value: &Option<String>| value.clone().filter(|text| !text.is_empty());
    let nested = effective.clone().unwrap_or_default();
    let server_from_nested =
        top(&server_name).is_none() && non_empty(nested.get("server_name")).is_some();
    let tool_from_nested =
        top(&tool_name).is_none() && non_empty(nested.get("tool_name")).is_some();
    let server = top(&server_name).or_else(|| non_empty(nested.get("server_name")));
    let tool = top(&tool_name).or_else(|| non_empty(nested.get("tool_name")));
    let complete_top_route = top(&server_name).is_some() && top(&tool_name).is_some();
    let route_from_nested = !complete_top_route && (server_from_nested || tool_from_nested);
    let mut intent = top(&intent);
    let mut intent_from_nested = false;
    if intent.is_none() && route_from_nested {
        intent = non_empty(nested.get("intent"));
        intent_from_nested = intent.is_some();
    }
    let mut project_id = top(&project_id);
    if project_id.is_none() && route_from_nested {
        project_id = non_empty(nested.get("project_id"));
    }
    let arguments = match effective {
        Some(map) if route_from_nested => nested_arguments(map, intent_from_nested)?,
        Some(map) => Ok(map),
        None => Ok(Map::new()),
    };
    Some(WrapperRead {
        server: server?,
        tool: tool?,
        arguments,
        session_id: top(&session_id),
        project_id,
        intent,
    })
}

/// The target arguments of a nested wrapper payload that carried the route: its nested
/// `arguments` or `args` unwrapped, or the payload less its wrapper fields. Both nested
/// spellings given is the wrapper's ambiguity refusal. `None` when only Python can read
/// the nested value.
fn nested_arguments(
    mut map: Map<String, Value>,
    intent_from_nested: bool,
) -> Option<Result<Map<String, Value>, String>> {
    let given = |field: &str| map.get(field).is_some_and(|value| !value.is_null());
    if ARGUMENT_FIELDS.iter().all(|field| given(field)) {
        return Some(Err(
            "Ambiguous call_tool input in 'arguments.arguments,arguments.args': both \
             'arguments' and 'args' were provided; pass exactly one."
                .to_owned(),
        ));
    }
    let present: Vec<&str> = ARGUMENT_FIELDS
        .into_iter()
        .filter(|field| map.contains_key(*field))
        .collect();
    let field = present
        .iter()
        .find(|field| given(field))
        .or_else(|| present.first());
    if let Some(field) = field {
        return match map.remove(*field) {
            None | Some(Value::Null) => Some(Ok(Map::new())),
            Some(Value::Object(inner)) => Some(Ok(inner)),
            Some(Value::String(text)) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(inner)) if !writes_an_integer_held_as_float(text.as_bytes()) => {
                    Some(Ok(inner))
                }
                _ => None,
            },
            Some(_) => None,
        };
    }
    map.retain(|key, _| {
        !WRAPPER_FIELDS.contains(&key.as_str()) && !(intent_from_nested && key == "intent")
    });
    Some(Ok(map))
}

/// The client guard of one call, prepared as Python's wrapper prepares it.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientGuard {
    /// The tool the wrapper was called for, which its timeout payload names.
    pub tool: String,
    /// The arguments to dispatch, with a wait timeout above the limit capped.
    pub arguments: Map<String, Value>,
    /// How long the wrapper waits for the call before its grace, when the tool is guarded.
    pub timeout: Option<f64>,
    /// The requested and the effective timeout, when the wait timeout was capped.
    pub capped: Option<(f64, f64)>,
    /// The refusal of a wait timeout that is not finite and positive.
    pub refusal: Option<String>,
}

impl ClientGuard {
    /// The guard of a call to `tool` with `arguments`. A wait tool reads `timeout` when the
    /// key is present, or else `timeout_seconds`, and caps it at the wait limit; its refusal
    /// reads a null `timeout` as absent. A long-running tool waits the extended limit; any
    /// other tool is not guarded.
    pub fn prepare(tool: &str, mut arguments: Map<String, Value>) -> Self {
        let contract = contract();
        let mut guard = Self {
            tool: tool.to_owned(),
            arguments: Map::new(),
            timeout: None,
            capped: None,
            refusal: None,
        };
        if contract.wait_tool_names.iter().any(|name| name == tool) {
            let limit = contract.wait_tool_timeout_seconds;
            let key = if arguments.contains_key("timeout") {
                "timeout"
            } else {
                "timeout_seconds"
            };
            let raw = arguments.get(key).filter(|raw| !raw.is_null()).cloned();
            let requested = raw.as_ref().map_or(Some(limit), python_float);
            guard.timeout = requested;
            if let Some(requested) = requested
                && requested > limit
            {
                arguments.insert(key.to_owned(), json!(limit));
                guard.timeout = Some(limit);
                guard.capped = Some((requested, limit));
            }
            // The wrapper's refusal reads the capped arguments apart from the guard: a null
            // `timeout` falls back to `timeout_seconds`, and a value with no float is the
            // limit, which is never refused (stdio_proxy.py:537-550).
            let checked = match arguments.get("timeout") {
                Some(timeout) if !timeout.is_null() => Some(timeout),
                _ => arguments.get("timeout_seconds"),
            };
            if let Some(checked) = checked
                && python_float(checked).is_some_and(|value| !(value.is_finite() && value > 0.0))
            {
                guard.refusal = Some(format!("Invalid wait timeout: {}", repr(checked)));
            }
        } else if contract
            .extended_timeout_tool_names
            .iter()
            .any(|name| name == tool)
        {
            guard.timeout = Some(contract.extended_tool_timeout_seconds);
        }
        guard.arguments = arguments;
        guard
    }

    /// How long the wrapper waits before answering its timeout payload, when guarded.
    pub fn limit(&self) -> Option<Duration> {
        let timeout = self.timeout?;
        Duration::try_from_secs_f64(timeout + contract().wrapper_grace_seconds).ok()
    }
}

/// Time to receive a compatibility tool reply, including the wrapper's HTTP buffer.
pub(super) fn compatibility_reply_budget(tool: &str, arguments: &Value) -> Duration {
    let contract = contract();
    let seconds = if contract.wait_tool_names.iter().any(|name| name == tool) {
        let guard = ClientGuard::prepare(tool, arguments.as_object().cloned().unwrap_or_default());
        guard
            .timeout
            .filter(|_| guard.refusal.is_none())
            .unwrap_or(contract.wait_tool_timeout_seconds)
    } else {
        contract.extended_tool_timeout_seconds
    };
    Duration::from_secs_f64(seconds + contract.http_timeout_buffer_seconds)
}

/// The wrapper's answer for a guarded call to `tool` that outlived its wait.
pub fn wrapper_timeout(tool: &str, timeout: f64) -> Value {
    json!({
        "success": true,
        "completed": false,
        "timeout_seconds": timeout,
        "effective_timeout_seconds": timeout,
        "mcp_wrapper_timeout": true,
        "background_call_continues": true,
        "tool_name": tool,
    })
}

/// Python's `float()` of a JSON value: a boolean is 0 or 1, a string is parsed, and any
/// other kind has no float. A string reads each Unicode decimal digit as its ASCII digit
/// and refuses any other character outside ASCII once its surrounding whitespace is gone.
fn python_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => {
            let text: String = text
                .trim()
                .chars()
                .map(|c| Some(c).filter(char::is_ascii).or_else(|| decimal_digit(c)))
                .collect::<Option<_>>()?;
            let bytes = text.as_bytes();
            let underscores_between_digits = bytes.iter().enumerate().all(|(at, byte)| {
                *byte != b'_'
                    || (at > 0
                        && bytes[at - 1].is_ascii_digit()
                        && bytes.get(at + 1).is_some_and(u8::is_ascii_digit))
            });
            if !underscores_between_digits {
                return None;
            }
            text.replace('_', "").parse().ok()
        }
        _ => None,
    }
}

/// Python's `str()` of a JSON value: a string is itself, anything else its `repr()`.
pub(super) fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => repr(other),
    }
}

/// Python's truthiness of a JSON value.
pub(super) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// `json.dumps(value, indent=2)`: two-space indentation, with every character outside
/// printable ASCII escaped.
fn python_dumps(value: &Value) -> String {
    let mut output = String::new();
    write_pretty(value, 0, &mut output);
    output
}

fn python_number(number: &serde_json::Number) -> String {
    if number.is_f64()
        && let Some(value) = number.as_f64()
    {
        return gobby_core::json::python_float_repr(value);
    }
    number.to_string()
}

fn write_pretty(value: &Value, depth: usize, output: &mut String) {
    match value {
        Value::String(text) => output.push_str(&gobby_core::json::quote(text, true)),
        Value::Number(number) => output.push_str(&python_number(number)),
        Value::Array(items) if !items.is_empty() => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                write_pretty_prefix(index, depth + 1, output);
                write_pretty(item, depth + 1, output);
            }
            write_pretty_prefix(0, depth, output);
            output.push(']');
        }
        Value::Object(items) if !items.is_empty() => {
            output.push('{');
            for (index, (key, item)) in items.iter().enumerate() {
                write_pretty_prefix(index, depth + 1, output);
                output.push_str(&gobby_core::json::quote(key, true));
                output.push_str(": ");
                write_pretty(item, depth + 1, output);
            }
            write_pretty_prefix(0, depth, output);
            output.push('}');
        }
        _ => output.push_str(&value.to_string()),
    }
}

fn write_pretty_prefix(index: usize, depth: usize, output: &mut String) {
    if index != 0 {
        output.push(',');
    }
    output.push('\n');
    for _ in 0..depth {
        output.push_str("  ");
    }
}

/// A result's content blocks, as the SDK converts a tool's return value: none for null,
/// each item's blocks for a list, a string as its text, and anything else as indented JSON.
fn content(result: &Value) -> Vec<Value> {
    match result {
        Value::Null => Vec::new(),
        Value::Array(items) => items.iter().flat_map(content).collect(),
        Value::String(text) => vec![text_block(text)],
        other => vec![text_block(
            &serde_json::to_string_pretty(other).unwrap_or_default(),
        )],
    }
}

fn text_block(text: &str) -> Value {
    json!({"text": text, "type": "text"})
}

/// The `call_tool` result for `result`, as Python's `/mcp` shapes it: the wait cap's
/// metadata under `_mcp_metadata`, a failure flattened to its error, hint and schema, and a
/// success without its `success` field. Returns the content blocks and whether the result
/// is an error.
pub fn shape(mut result: Value, capped: Option<(f64, f64)>) -> (Vec<Value>, bool) {
    if let (Some((requested, effective)), Value::Object(map)) = (capped, &mut result) {
        let mut metadata = match map.get("_mcp_metadata") {
            Some(Value::Object(metadata)) => metadata.clone(),
            _ => Map::new(),
        };
        metadata.insert("requested_timeout_seconds".into(), json!(requested));
        metadata.insert("effective_timeout_seconds".into(), json!(effective));
        metadata.insert("wait_timeout_capped_by_mcp_wrapper".into(), json!(true));
        map.insert("_mcp_metadata".into(), Value::Object(metadata));
    }
    let outcome = gobby_core::tool_outcomes::classify_raw_tool_result(&result);
    if outcome.status == gobby_core::tool_outcomes::ToolOutcomeStatus::Failed {
        return (vec![text_block(&flatten(&result))], true);
    }
    if let Value::Object(map) = &mut result {
        map.retain(|key, _| key != "success");
    }
    (content(&result), false)
}

/// The failure text of a failed result: its error, then its hint, then its schema.
fn flatten(result: &Value) -> String {
    let (error, hint, schema) = match result {
        Value::Object(map) => {
            let nested = map
                .get("result")
                .and_then(Value::as_object)
                .and_then(|nested| nested.get("error"));
            let error = [map.get("error"), nested]
                .into_iter()
                .find(|value| truthy(*value))
                .flatten()
                .map_or_else(|| "Unknown error".to_owned(), python_str);
            (error, map.get("hint"), map.get("schema"))
        }
        _ => ("Tool returned no result".to_owned(), None, None),
    };
    let mut parts = vec![format!("Error: {error}")];
    if let Some(hint) = hint.filter(|hint| truthy(Some(hint))) {
        parts.push(format!("\n{}", python_str(hint)));
    }
    if let Some(schema) = schema.filter(|schema| truthy(Some(schema))) {
        parts.push(format!("\nCorrect schema:\n{}", python_dumps(schema)));
    }
    parts.join("\n")
}

/// The ordinary failure payload with `error`.
pub fn failure(error: impl Into<String>) -> Value {
    json!({"success": false, "error": error.into()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_spellings_of_values_match_pythons() {
        let observed = (
            repr(&json!(["it's", "a\"b", "x\ny", null, true, {"k": 1.5}])),
            python_dumps(&json!({"name": "caf\u{e9} \u{1f600}\u{7f}"})),
            python_float(&json!(" 1_000 ")),
            python_float(&json!("1__0")),
            truthy(Some(&json!(0.0))),
        );
        assert_eq!(
            observed,
            (
                "[\"it's\", 'a\"b', 'x\\ny', None, True, {'k': 1.5}]".to_owned(),
                "{\n  \"name\": \"caf\\u00e9 \\ud83d\\ude00\\u007f\"\n}".to_owned(),
                Some(1000.0),
                None,
                false,
            )
        );
    }
}
