//! MCP tool-field normalization helpers (`_normalization_mcp.py`). The `call_tool`
//! wrapper canonicalization they import is gobby-core's `mcp_canonical`, shared with gmcp.
//!
//! Every JSON decode here is serde_json's: Python's `json.loads` also accepts `NaN`,
//! `Infinity`, lone surrogate escapes, nesting past 128 levels and integers beyond 64 bits
//! exactly, which serde_json rejects or rounds.

use gobby_core::mcp_canonical::{WrapperRefusal, canonicalize, canonicalize_wrapper};
use serde_json::{Map, Value};

/// `_normalization_mcp._parse_json_object` (:9).
pub(crate) fn parse_json_object(text: &Value) -> Option<Map<String, Value>> {
    parse_object_text(text.as_str()?)
}

fn parse_object_text(text: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// `_normalization_mcp._extract_mcp_content_object` (:19).
pub(crate) fn extract_mcp_content_object(content: Option<&Value>) -> Option<Map<String, Value>> {
    content?.as_array()?.iter().find_map(|item| {
        let item = item.as_object()?;
        if item.get("type").and_then(Value::as_str) != Some("text") {
            return None;
        }
        parse_json_object(item.get("text")?)
    })
}

/// `_normalization_mcp._unwrap_mcp_tool_output` (:31) until no step applies. Python stops
/// after 8 steps and leaves the rest wrapped; this loop has no step cap. Each repeated step,
/// a list block's text or an `output` string, parses JSON held inside the current value, so
/// every step shrinks the value and the loop ends.
pub(crate) fn unwrap_mcp_tool_output(mut tool_output: Value) -> Value {
    loop {
        match unwrap_step(tool_output) {
            Step::Again(inner) => tool_output = inner,
            Step::Done(value) => return value,
        }
    }
}

fn is_present(value: Option<&Value>) -> bool {
    value.is_some_and(|value| !value.is_null())
}

/// One unwrap step: a payload that may hold another envelope, or the final payload.
enum Step {
    Again(Value),
    Done(Value),
}

fn unwrap_step(tool_output: Value) -> Step {
    let mut map = match tool_output {
        Value::Array(_) => {
            return match extract_mcp_content_object(Some(&tool_output)) {
                Some(parsed) => Step::Again(Value::Object(parsed)),
                None => Step::Done(tool_output),
            };
        }
        Value::Object(map) => map,
        other => return Step::Done(other),
    };

    if is_present(map.get("structuredContent")) {
        return Step::Done(map.remove("structuredContent").unwrap_or_default());
    }
    let result = map.get("result").and_then(Value::as_object);
    if let Some(result) = result
        && is_present(result.get("structuredContent"))
    {
        return Step::Done(
            result
                .get("structuredContent")
                .cloned()
                .unwrap_or_default(),
        );
    }
    if let Some(parsed) = extract_mcp_content_object(map.get("content")) {
        return Step::Done(Value::Object(parsed));
    }
    if let Some(parsed) = result.and_then(|result| extract_mcp_content_object(result.get("content")))
    {
        return Step::Done(Value::Object(parsed));
    }
    if let Some(parsed) = map.get("output").and_then(parse_json_object) {
        return Step::Again(Value::Object(parsed));
    }
    Step::Done(Value::Object(map))
}

/// Python `dict.pop(key, None)`: removes without reordering the remaining keys.
fn pop_key(map: &mut Map<String, Value>, key: &str) {
    if map.contains_key(key) {
        map.retain(|known, _| known != key);
    }
}

fn set_default(map: &mut Map<String, Value>, key: &str, value: &str) {
    map.entry(key)
        .or_insert_with(|| Value::String(value.to_owned()));
}

/// The `mcp__<server>__<tool>` spelling of an adapter-specific MCP tool name, if any.
fn canonical_mcp_name(tool_name: &str) -> Option<String> {
    // Single underscore (ACP CLIs): `mcp_<server>_<tool>`.
    if !tool_name.starts_with("mcp__")
        && let Some(suffix) = tool_name.strip_prefix("mcp_")
        && let Some(index) = suffix.find('_').filter(|index| *index > 0)
    {
        return Some(format!(
            "mcp__{}__{}",
            &suffix[..index],
            &suffix[index + 1..]
        ));
    }
    // Triple underscore (Droid): `<server>___<tool>`. Its result starts with `mcp_`, so
    // the double-underscore rewrite below never applies after it.
    if !tool_name.starts_with("mcp__")
        && let Some((server, tool)) = tool_name.split_once("___")
        && !server.is_empty()
        && !tool.is_empty()
    {
        return Some(format!("mcp__{server}__{tool}"));
    }
    // Double underscore (Grok): `<server>__<tool>`.
    if !tool_name.starts_with("mcp_")
        && let Some((server, tool)) = tool_name.split_once("__")
        && !server.is_empty()
        && !tool.is_empty()
    {
        return Some(format!("mcp__{server}__{tool}"));
    }
    None
}

/// `_normalization_mcp.normalize_mcp_fields` (:84): normalizes `data` in place.
///
/// Python raises on a present non-string `tool_name`; here it is read as `""`.
pub fn normalize_mcp_fields(data: &mut Map<String, Value>) {
    let mut tool_name = data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    // 0. A non-string `mcp_server` (an object) is replaced by the parsed name below.
    if data
        .get("mcp_server")
        .is_some_and(|server| !server.is_string())
    {
        pop_key(data, "mcp_server");
    }

    if let Some(canonical) = canonical_mcp_name(&tool_name) {
        data.insert("tool_name".to_owned(), Value::String(canonical.clone()));
        tool_name = canonical;
    }

    // 1a. `mcp__<server>__<tool>`.
    if tool_name.starts_with("mcp__") {
        let parts: Vec<&str> = tool_name.splitn(3, "__").collect();
        if let [_, server, tool] = parts.as_slice() {
            set_default(data, "mcp_server", server);
            set_default(data, "mcp_tool", tool);
        }
    }

    // 1b. The call_tool wrapper, canonicalized as the proxy dispatches it.
    if matches!(tool_name.as_str(), "call_tool" | "mcp__gobby__call_tool") {
        canonicalize_call_tool_event(data, tool_name.starts_with("mcp__"));
    }

    // 2. `tool_result`, then `tool_response`, aliases `tool_output`.
    for alias in ["tool_result", "tool_response"] {
        if !data.contains_key("tool_output")
            && let Some(value) = data.get(alias).cloned()
        {
            data.insert("tool_output".to_owned(), value);
        }
    }

    // 2c. JSON text output becomes the object it encodes.
    if let Some(parsed) = data.get("tool_output").and_then(parse_json_object) {
        data.insert("tool_output".to_owned(), Value::Object(parsed));
    }

    // 2d. Standard MCP result envelopes unwrap to the semantic payload.
    if let Some(output) = data.get_mut("tool_output") {
        *output = unwrap_mcp_tool_output(output.take());
    }
}

fn non_empty_text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Step 1b of `normalize_mcp_fields` (:166).
fn canonicalize_call_tool_event(data: &mut Map<String, Value>, prefixed: bool) {
    let (mut inner_server, mut inner_tool) = (None, None);
    if let Some(Value::Object(raw)) = data.get("tool_input") {
        let tool_input = canonical_call_tool_input(raw);
        let raw_arguments = match raw.get("arguments") {
            Some(Value::Null) | None => raw.get("args"),
            given => given,
        };
        let coerced = raw_arguments.is_some_and(Value::is_string)
            && tool_input.get("arguments").is_some_and(Value::is_object);
        inner_server = non_empty_text(tool_input.get("server_name"));
        inner_tool = non_empty_text(tool_input.get("tool_name"));
        data.insert("tool_input".to_owned(), Value::Object(tool_input));
        if coerced {
            data.insert("_input_coerced".to_owned(), Value::Bool(true));
        }
    }
    let replace = prefixed && (inner_server.is_some() || inner_tool.is_some());
    if replace {
        // The wrapper is not the semantic target: drop its prefix-parsed fields.
        pop_key(data, "mcp_server");
        pop_key(data, "mcp_tool");
    }
    // A plain call_tool keeps externally set values.
    for (key, inner) in [("mcp_server", inner_server), ("mcp_tool", inner_tool)] {
        if let Some(inner) = inner
            && (replace || !data.contains_key(key))
        {
            data.insert(key.to_owned(), Value::String(inner));
        }
    }
}

/// `_call_tool_wrapper.canonical_call_tool_input` (:220), through the one shared
/// canonicalizer in gobby-core.
pub(crate) fn canonical_call_tool_input(tool_input: &Map<String, Value>) -> Map<String, Value> {
    if non_object_argument_field(tool_input).is_some() {
        return tool_input.clone();
    }
    let Ok(Value::Object(wrapper)) = canonicalize(&Value::Object(tool_input.clone())) else {
        return tool_input.clone();
    };
    let mut canonical: Map<String, Value> = tool_input
        .iter()
        .filter(|(key, _)| *key != "args")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for field in ["server_name", "tool_name", "arguments", "project_id", "intent"] {
        match wrapper.get(field).filter(|value| !value.is_null()) {
            Some(value) => {
                canonical.insert(field.to_owned(), value.clone());
            }
            None => pop_key(&mut canonical, field),
        }
    }
    canonical
}

/// `_call_tool_wrapper._non_object_argument_field` (:288).
fn non_object_argument_field(tool_input: &Map<String, Value>) -> Option<&'static str> {
    ["arguments", "args"].into_iter().find(|field| {
        tool_input
            .get(*field)
            .is_some_and(|value| !matches!(value, Value::Null | Value::String(_) | Value::Object(_)))
    })
}

/// `_call_tool_wrapper._string_refusal_code` (:296).
fn string_refusal_code(raw: &str) -> &'static str {
    if serde_json::from_str::<Value>(raw).is_ok() {
        "non_object_json"
    } else {
        "invalid_json"
    }
}

/// `_call_tool_wrapper.call_tool_arguments_refusal` (:252): the field and code the proxy
/// refuses this wrapper's target arguments with, or None when it would dispatch them.
pub(crate) fn call_tool_arguments_refusal(
    tool_input: &Map<String, Value>,
) -> Option<(String, &'static str)> {
    if let Some(field) = non_object_argument_field(tool_input) {
        return Some((field.to_owned(), "non_object"));
    }
    let arguments = match canonicalize_wrapper(&Value::Object(tool_input.clone())) {
        Ok(mut wrapper) => wrapper["arguments"].take(),
        Err(WrapperRefusal::Ambiguous { field }) => return Some((field, "ambiguous_alias")),
        Err(WrapperRefusal::Input { field, raw }) => {
            // Python passes a string here; any other value is not a JSON document.
            let code = raw.as_str().map_or("non_object", string_refusal_code);
            return Some((field, code));
        }
    };
    let field = if tool_input.get("arguments").is_some_and(|value| !value.is_null()) {
        "arguments"
    } else {
        "args"
    };
    match arguments {
        Value::Null | Value::Object(_) => None,
        Value::String(raw) => Some((field.to_owned(), string_refusal_code(&raw))),
        _ => Some((field.to_owned(), "non_object")),
    }
}
