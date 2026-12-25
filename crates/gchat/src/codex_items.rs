//! Codex `item/*` notification normalization for the chat runtime.
//!
//! The caller supplies display normalization, tool-input error detection, and the
//! tool-name map.

use gobby_runtime::classifier::shlex;
use gobby_sessions::execution_chain::{
    DIRECT_EXEC_NAMES, FUNCTIONS_EXEC_NAMES, extract_direct_exec_command,
    extract_direct_exec_terminal_result, extract_direct_exec_workdir,
    extract_functions_exec_command, functions_exec_shell_input,
};
use serde_json::{Map, Value, json};

const TOOL_ITEM_TYPES: &[&str] = &[
    "commandExecution",
    "dynamicToolCall",
    "fileChange",
    "mcpToolCall",
];
const TOOLISH_FIELDS: &[&str] = &[
    "name",
    "tool",
    "toolName",
    "tool_name",
    "arguments",
    "toolArgs",
    "tool_input",
    "input",
    "output",
    "contentItems",
    "result",
    "toolResult",
    "callId",
    "call_id",
    "toolUseId",
    "tool_use_id",
];

/// Maps provider tool names to canonical names.
pub type ToolNameMap<'a> = &'a [(&'a str, &'a str)];

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn first_truthy<'a>(item: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| item.get(*key))
        .find(|value| truthy(value))
}

fn item_type(item: &Map<String, Value>) -> Option<&Value> {
    first_truthy(item, &["type", "itemType"])
}

fn has_tool_field(item: &Map<String, Value>) -> bool {
    TOOLISH_FIELDS.iter().any(|key| item.contains_key(*key))
}

/// Extracts a nested or flattened item payload, inheriting a notification's `cwd`.
pub fn extract_completed_item_payload(params: &Map<String, Value>) -> Map<String, Value> {
    if let Some(item) = params.get("item").and_then(Value::as_object) {
        let mut item = item.clone();
        if let Some(cwd) = params.get("cwd").filter(|value| value.is_string()) {
            item.entry("cwd").or_insert_with(|| cwd.clone());
        }
        return item;
    }
    if has_tool_field(params) || params.contains_key("type") || params.contains_key("itemType") {
        return params.clone();
    }
    Map::new()
}

/// Identifies the item types and field shapes used for tool execution.
pub fn looks_like_tool_item(item: &Map<String, Value>) -> bool {
    item_type(item)
        .and_then(Value::as_str)
        .is_some_and(|kind| TOOL_ITEM_TYPES.contains(&kind))
        || TOOL_ITEM_TYPES
            .iter()
            .any(|kind| item.get(*kind).is_some_and(Value::is_object))
        || has_tool_field(item)
}

/// Extracts the shell script and working directory from a command item.
pub fn codex_command_input(payload: &Map<String, Value>) -> Map<String, Value> {
    let Some(command) = first_truthy(payload, &["parsedCmd", "command"]).and_then(Value::as_str)
    else {
        return Map::new();
    };
    let argv = shlex::split(command);
    let command = match argv.as_deref() {
        Ok([shell, flag, script])
            if matches!(shell.rsplit('/').next(), Some("bash" | "sh" | "zsh"))
                && matches!(flag.as_str(), "-c" | "-lc") =>
        {
            script
        }
        _ => command,
    };
    let mut input = Map::from_iter([("command".into(), command.into())]);
    if let Some(cwd) = payload
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty())
    {
        input.insert("cwd".into(), cwd.into());
    }
    input
}

/// Parses MCP object arguments while retaining a separate malformed-input result.
pub fn parse_mcp_arguments(raw: &Value) -> Option<Map<String, Value>> {
    match raw {
        Value::Object(object) => Some(object.clone()),
        Value::String(text) => serde_json::from_str(text).ok(),
        Value::Null => Some(Map::new()),
        _ => None,
    }
}

fn dynamic_tool_name(item: &Map<String, Value>) -> String {
    let Some(name) = first_truthy(item, &["tool", "name", "toolName"]).and_then(Value::as_str)
    else {
        return String::new();
    };
    match item.get("namespace").and_then(Value::as_str) {
        Some(namespace) if !namespace.is_empty() && !name.contains('.') => {
            format!("{namespace}.{name}")
        }
        _ => name.to_owned(),
    }
}

fn provider_tool_name(item: &Map<String, Value>, kind: &str) -> Option<String> {
    if let Some(name) = first_truthy(item, &["tool_name", "toolName", "name"]) {
        return name.as_str().map(str::to_owned);
    }
    match kind {
        "dynamicToolCall" => Some(dynamic_tool_name(item)).filter(|name| !name.is_empty()),
        "mcpToolCall" => {
            let server = first_truthy(item, &["server", "serverName"])?.as_str()?;
            let tool = first_truthy(item, &["tool", "toolName", "name"])?.as_str()?;
            Some(format!("mcp__{server}__{tool}"))
        }
        _ => None,
    }
}

/// Normalizes a tool item and passes the complete event to the caller's display normalizer.
pub fn build_tool_event_data<E>(
    item: &Map<String, Value>,
    tool_name_map: ToolNameMap<'_>,
    normalize_display: impl FnOnce(&mut Map<String, Value>) -> Result<(), E>,
) -> Result<Map<String, Value>, E> {
    let kind_value = item_type(item);
    let kind = kind_value.and_then(Value::as_str).unwrap_or_default();
    let mut event = item
        .get(kind)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    event.extend(item.clone());

    if let Some(raw_name) = provider_tool_name(&event, kind) {
        let name = tool_name_map
            .iter()
            .find(|(alias, _)| *alias == raw_name)
            .map_or(raw_name.as_str(), |(_, canonical)| *canonical);
        event.entry("tool_name").or_insert_with(|| name.into());
    } else if let Some(name) = match kind {
        "commandExecution" => Some("Bash"),
        "fileChange" => Some("Write"),
        _ => None,
    } {
        event.entry("tool_name").or_insert_with(|| name.into());
    }

    if !event.contains_key("tool_input") {
        if let Some(arguments) = event
            .get("arguments")
            .filter(|_| !event.contains_key("toolArgs"))
        {
            event.insert("toolArgs".into(), arguments.clone());
        } else if let Some(input) = event.get("input") {
            event.insert("tool_input".into(), input.clone());
        }
    }
    match kind {
        "fileChange" => {
            if let Some(input) = event.get_mut("tool_input").filter(|input| input.is_array()) {
                *input = Value::Object(Map::from_iter([("changes".into(), input.take())]));
            }
        }
        "commandExecution" => {
            if !event.contains_key("tool_input") {
                event.insert(
                    "tool_input".into(),
                    Value::Object(codex_command_input(&event)),
                );
            }
            let response = json!({"output": event.get("aggregatedOutput"), "exitCode": event.get("exitCode"), "status": event.get("status")});
            event.insert("tool_response".into(), response);
        }
        "dynamicToolCall" => normalize_dynamic_tool(&mut event),
        _ => {}
    }
    if !event.contains_key("tool_response")
        && !event.contains_key("tool_result")
        && let Some(response) = event.get("output").or_else(|| event.get("result"))
    {
        event.insert("tool_response".into(), response.clone());
    }
    if !event.contains_key("item_id") {
        let id = first_truthy(&event, &["id", "itemId"])
            .cloned()
            .unwrap_or_else(|| "".into());
        event.insert("item_id".into(), id);
    }
    event
        .entry("item_type")
        .or_insert_with(|| kind_value.cloned().unwrap_or_else(|| "".into()));
    event.entry("status").or_insert_with(|| "".into());
    normalize_display(&mut event)?;
    Ok(event)
}

fn normalize_dynamic_tool(event: &mut Map<String, Value>) {
    let response = json!({"content": event.get("contentItems"), "success": event.get("success"), "status": event.get("status")});
    event.insert("tool_response".into(), response);
    let name = dynamic_tool_name(event);
    let arguments = event.get("arguments").unwrap_or(&Value::Null);
    if FUNCTIONS_EXEC_NAMES.contains(&name.as_str()) {
        let command = extract_functions_exec_command(arguments);
        if arguments.is_string() && !event.contains_key("tool_input") {
            event.insert("tool_input".into(), json!({"arguments": arguments}));
        }
        if let Some(command) = command {
            event.insert("_original_tool_name".into(), name.into());
            event.insert("_dynamic_exec_command".into(), command.into());
        }
    } else if DIRECT_EXEC_NAMES.contains(&name.as_str())
        && let Some(command) = extract_direct_exec_command(arguments)
    {
        let mut input = Map::from_iter([("command".into(), command.into())]);
        if let Some(workdir) = extract_direct_exec_workdir(arguments) {
            input.insert("workdir".into(), workdir.into());
        }
        let output = event.get("contentItems").cloned().unwrap_or(Value::Null);
        let mut texts = Vec::new();
        collect_output_texts(&output, &mut texts);
        if let Some(result) = extract_direct_exec_terminal_result(&Value::Array(texts)) {
            event.insert("tool_result".into(), Value::Object(result));
        }
        event.insert("_original_tool_name".into(), name.into());
        event.insert("tool_name".into(), "Bash".into());
        event.insert("tool_input".into(), Value::Object(input));
        event.insert("_direct_exec_native_output".into(), output);
    }
}

// Chat only accepts `content` and `output` as nested wrapper keys.
fn collect_output_texts(value: &Value, texts: &mut Vec<Value>) {
    match value {
        Value::String(_) => texts.push(value.clone()),
        Value::Array(items) => {
            for item in items {
                if let Some(text) = item.get("text").filter(|text| text.is_string()) {
                    texts.push(text.clone());
                } else {
                    collect_output_texts(item, texts);
                }
            }
        }
        Value::Object(object) => {
            for key in ["content", "output"] {
                if let Some(child) = object.get(key) {
                    collect_output_texts(child, texts);
                }
            }
        }
        _ => {}
    }
}

/// Extracts a tool name and input from an item/started notification.
pub fn build_pre_tool_lifecycle_payload<E>(
    params: &Map<String, Value>,
    tool_name_map: ToolNameMap<'_>,
    normalize_display: impl FnOnce(&mut Map<String, Value>) -> Result<(), E>,
    tool_input_error: impl FnOnce(&Map<String, Value>) -> Option<String>,
) -> Result<Option<(String, Value)>, E> {
    let item = extract_completed_item_payload(params);
    if !looks_like_tool_item(&item)
        || item_type(&item).and_then(Value::as_str) == Some("contextCompaction")
    {
        return Ok(None);
    }
    let mut event = build_tool_event_data(&item, tool_name_map, normalize_display)?;
    let Some(name) = event
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return Ok(None);
    };
    let name = name.to_owned();
    let original =
        first_truthy(&event, &["_original_tool_name", "tool_name"]).and_then(Value::as_str);
    if original.is_some_and(|name| FUNCTIONS_EXEC_NAMES.contains(&name))
        && let Some(arguments) = event
            .get("arguments")
            .filter(|arguments| arguments.is_string())
    {
        if let Some(input) = functions_exec_shell_input(arguments) {
            return Ok(Some(("Bash".into(), Value::Object(input))));
        }
        return Ok(Some((name, json!({"arguments": arguments}))));
    }
    if let Some(raw) = event
        .get("tool_input")
        .filter(|raw| !raw.is_null() && !raw.is_object())
    {
        return Ok(Some((name, raw.clone())));
    }
    if let Some(field) = tool_input_error(&event) {
        let field = if field == "tool_input" {
            "input"
        } else {
            &field
        };
        let raw = event
            .get(field)
            .filter(|raw| !raw.is_null() && !raw.is_object())
            .or_else(|| {
                item.get("tool_input")
                    .filter(|raw| !raw.is_null() && !raw.is_object())
            });
        return Ok(Some((name, raw.cloned().unwrap_or_else(|| "".into()))));
    }
    let input = event
        .remove("tool_input")
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()));
    Ok(Some((name, input)))
}
