//! ACP notification and content normalization (`acp_stream.py`, `acp_content.py`,
//! `acp_commands.py`, `acp_tool_names.py`).

use serde_json::{Map, Value, json};

static NULL: Value = Value::Null;

/// Python truthiness of a JSON value.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `str()` of a JSON scalar.
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// Python `repr()` of a JSON value, for diagnostics.
pub(crate) fn py_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let entries: Vec<String> = map
                .iter()
                .map(|(key, item)| format!("{}: {}", py_repr(&json!(key)), py_repr(item)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        other => py_str(other),
    }
}

/// Python `a or b`.
fn py_or<'a>(first: &'a Value, second: &'a Value) -> &'a Value {
    if truthy(first) { first } else { second }
}

pub(crate) fn field<'a>(map: &'a Map<String, Value>, key: &str) -> &'a Value {
    map.get(key).unwrap_or(&NULL)
}

/// Python `str.splitlines(keepends=False)` boundaries.
pub(crate) fn py_splitlines(text: &str) -> Vec<&str> {
    py_splitlines_keepends(text)
        .into_iter()
        .map(|line| {
            line.strip_suffix("\r\n")
                .or_else(|| line.strip_suffix(is_line_boundary))
                .unwrap_or(line)
        })
        .collect()
}

fn is_line_boundary(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Python `str.splitlines(keepends=True)`.
pub(crate) fn py_splitlines_keepends(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if !is_line_boundary(ch) {
            continue;
        }
        let mut end = index + ch.len_utf8();
        if ch == '\r'
            && let Some(&(next, '\n')) = chars.peek()
        {
            end = next + 1;
            chars.next();
        }
        lines.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `acp_stream.normalize_notification`: returns (event type, data).
pub(crate) fn normalize_notification(raw: &Map<String, Value>) -> (String, Value) {
    let method = raw.get("method").and_then(Value::as_str).unwrap_or("");
    let params = match raw.get("params") {
        Some(Value::Object(params)) => params.clone(),
        _ => Map::new(),
    };
    let params_or_raw = |params: Map<String, Value>| {
        if params.is_empty() {
            Value::Object(raw.clone())
        } else {
            Value::Object(params)
        }
    };
    match method {
        "session/init" | "init" => ("init".into(), Value::Object(params)),
        "session/message" | "message" => {
            let role = params.get("role").cloned().unwrap_or(json!(""));
            let delta = params.get("delta").cloned().unwrap_or(json!(false));
            if role == "assistant" && truthy(&delta) {
                let content = params.get("content").cloned().unwrap_or(json!(""));
                return (
                    "content_delta".into(),
                    json!({"content": content, "role": role}),
                );
            }
            ("message".into(), Value::Object(params))
        }
        "session/update" => {
            let update = match params.get("update") {
                None => Map::new(),
                Some(Value::Object(update)) => update.clone(),
                Some(_) => return ("session/update".into(), params_or_raw(params)),
            };
            normalize_session_update(update, method)
        }
        "session/result" | "result" => {
            let stats = params
                .get("stats")
                .cloned()
                .unwrap_or_else(|| Value::Object(params.clone()));
            ("result".into(), json!({"stats": stats}))
        }
        "session/error" | "error" => {
            let message = params
                .get("message")
                .cloned()
                .unwrap_or(json!("Unknown error"));
            let code = field(&params, "code").clone();
            ("error".into(), json!({"message": message, "code": code}))
        }
        _ => {
            let event = if method.is_empty() { "unknown" } else { method };
            (event.into(), params_or_raw(params))
        }
    }
}

fn normalize_session_update(mut update: Map<String, Value>, method: &str) -> (String, Value) {
    let update_type = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let content = field(&update, "content").clone();
    let text = extract_text(&content);
    let message_id = field(&update, "messageId").clone();
    match update_type.as_str() {
        "agent_message_chunk" => (
            "content_delta".into(),
            json!({
                "content": text,
                "role": "assistant",
                "message_id": message_id,
                "content_blocks": normalize_acp_content_blocks(&content, false),
            }),
        ),
        "agent_thought_chunk" => (
            "thinking_delta".into(),
            json!({"content": text, "message_id": message_id}),
        ),
        "user_message_chunk" => (
            "message".into(),
            json!({"role": "user", "content": text, "message_id": message_id}),
        ),
        "plan" => ("plan_update".into(), Value::Object(update)),
        "current_mode_update" => {
            let mode = field(&update, "currentModeId").clone();
            update.insert("current_mode_id".into(), mode);
            ("current_mode_update".into(), Value::Object(update))
        }
        "session_info_update" => {
            let info = match update.get("sessionInfo") {
                Some(Value::Object(info)) => Value::Object(info.clone()),
                _ => json!({}),
            };
            update.insert("session_info".into(), info);
            ("session_info_update".into(), Value::Object(update))
        }
        "usage_update" => ("usage_update".into(), Value::Object(update)),
        "available_commands_update" => {
            if !update.contains_key("commands")
                && let Some(commands) = update.get("availableCommands").cloned()
            {
                update.insert("commands".into(), commands);
            }
            ("available_commands_update".into(), Value::Object(update))
        }
        "tool_call" => (
            "tool_call".into(),
            Value::Object(normalize_tool_call_update(&update)),
        ),
        "tool_call_update" => {
            let mut data = normalize_tool_call_update(&update);
            let status = data.get("tool_status").and_then(Value::as_str);
            if let Some(status @ ("completed" | "error")) = status {
                let failed = status == "error";
                let raw_output = field(&data, "raw_output").clone();
                let result = if raw_output.is_null() {
                    Value::Null
                } else {
                    json!({"kind": "json", "content": raw_output, "truncated": false})
                };
                let error = if failed {
                    tool_error(&raw_output)
                } else {
                    Value::Null
                };
                data.insert("success".into(), json!(!failed));
                data.insert("result".into(), result);
                data.insert("error".into(), error);
                return ("tool_result".into(), Value::Object(data));
            }
            data.insert("is_update".into(), json!(true));
            ("tool_call".into(), Value::Object(data))
        }
        "" => (method.into(), Value::Object(update)),
        other => (other.into(), Value::Object(update)),
    }
}

fn tool_error(raw_output: &Value) -> Value {
    let Value::Object(output) = raw_output else {
        return Value::Null;
    };
    ["error", "message"]
        .iter()
        .find_map(|key| {
            output
                .get(*key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        })
        .map_or(Value::Null, |text| json!(text))
}

fn content_blocks(content: &Value) -> Vec<&Map<String, Value>> {
    match content {
        Value::Object(block) => vec![block],
        Value::Array(items) => items.iter().filter_map(Value::as_object).collect(),
        _ => Vec::new(),
    }
}

fn block_text(block: &Map<String, Value>) -> &str {
    ["text", "content"]
        .iter()
        .find_map(|key| block.get(*key).and_then(Value::as_str))
        .unwrap_or("")
}

fn string_value<'a>(block: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        block
            .get(*key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    })
}

/// `acp_content.extract_text`.
pub(crate) fn extract_text(content: &Value) -> String {
    if let Value::String(text) = content {
        return text.clone();
    }
    let mut parts = Vec::new();
    for block in content_blocks(content) {
        match block.get("type") {
            None | Some(Value::Null) => push_nonempty(&mut parts, block_text(block).into()),
            Some(Value::String(kind)) if kind == "text" => {
                push_nonempty(&mut parts, block_text(block).into());
            }
            Some(Value::String(kind)) if kind == "content" => {
                push_nonempty(&mut parts, extract_text(field(block, "content")));
            }
            _ => {}
        }
    }
    parts.join("\n")
}

fn push_nonempty(parts: &mut Vec<String>, text: String) {
    if !text.is_empty() {
        parts.push(text);
    }
}

/// `acp_content.normalize_acp_content_blocks`.
pub(crate) fn normalize_acp_content_blocks(content: &Value, include_text: bool) -> Vec<Value> {
    let mut blocks = Vec::new();
    for block in content_blocks(content) {
        let kind = field(block, "type");
        match kind.as_str() {
            Some("text") => {
                let text = block_text(block);
                if include_text && !text.is_empty() {
                    blocks.push(json!({"type": "text", "content": text}));
                }
            }
            Some("content") => blocks.extend(normalize_acp_content_blocks(
                field(block, "content"),
                include_text,
            )),
            Some("resource_link") => blocks.push(normalize_resource_link(block)),
            Some("resource") => {
                let resource = match block.get("resource") {
                    Some(Value::Object(resource)) => resource.clone(),
                    _ => block.clone(),
                };
                blocks.push(json!({"type": "resource", "resource": resource}));
            }
            Some("image") => blocks.push(normalize_image_block(block)),
            Some("audio") => blocks.push(normalize_audio_block(block)),
            Some("diff") => blocks.push(json!({
                "type": "diff",
                "path": field(block, "path"),
                "old_text": field(block, "oldText"),
                "new_text": field(block, "newText"),
            })),
            Some("terminal") => blocks.push(json!({
                "type": "terminal",
                "terminal_id": field(block, "terminalId"),
            })),
            _ => {
                let label = if truthy(kind) {
                    py_str(kind)
                } else {
                    "unknown".into()
                };
                blocks.push(json!({"type": "unknown", "block_type": label, "raw": block}));
            }
        }
    }
    blocks
}

fn normalize_resource_link(block: &Map<String, Value>) -> Value {
    let mut normalized = Map::new();
    normalized.insert("type".into(), json!("resource_link"));
    normalized.insert(
        "uri".into(),
        json!(string_value(block, &["uri", "url"]).unwrap_or("")),
    );
    for (wire, ui) in [
        ("name", "name"),
        ("title", "name"),
        ("description", "description"),
        ("mimeType", "mime_type"),
        ("mime_type", "mime_type"),
    ] {
        if let Some(value) = string_value(block, &[wire]) {
            normalized.insert(ui.into(), json!(value));
        }
    }
    Value::Object(normalized)
}

fn normalize_image_block(block: &Map<String, Value>) -> Value {
    let mime = string_value(block, &["mimeType", "mime_type", "media_type"]);
    if let Some(data) = string_value(block, &["data"]) {
        let mut source = Map::new();
        source.insert("type".into(), json!("base64"));
        source.insert("data".into(), json!(data));
        if let Some(mime) = mime {
            source.insert("media_type".into(), json!(mime));
        }
        return json!({"type": "image", "source": source});
    }
    if let Some(uri) = string_value(block, &["uri", "url"]) {
        return json!({"type": "image", "url": uri});
    }
    let mut image = Map::new();
    image.insert("type".into(), json!("image"));
    image.extend(block.clone());
    Value::Object(image)
}

fn normalize_audio_block(block: &Map<String, Value>) -> Value {
    let empty = Map::new();
    let source = block
        .get("source")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let data = string_value(block, &["data"]).or_else(|| string_value(source, &["data"]));
    let uri =
        string_value(block, &["uri", "url"]).or_else(|| string_value(source, &["uri", "url"]));
    let mime_keys = ["mimeType", "mime_type", "media_type"];
    let mime = string_value(block, &mime_keys).or_else(|| string_value(source, &mime_keys));
    let mut audio = Map::new();
    audio.insert("type".into(), json!("audio"));
    for (key, value) in [("data", data), ("url", uri), ("mime_type", mime)] {
        if let Some(value) = value {
            audio.insert(key.into(), json!(value));
        }
    }
    Value::Object(audio)
}

/// `acp_content.normalize_tool_call_update`.
pub(crate) fn normalize_tool_call_update(update: &Map<String, Value>) -> Map<String, Value> {
    let tool_input = ["rawInput", "input"]
        .iter()
        .find_map(|key| update.get(*key).and_then(Value::as_object))
        .cloned()
        .unwrap_or_default();
    let status = match update.get("status") {
        Some(Value::String(status)) => json!(match status.as_str() {
            "in_progress" => "calling",
            "failed" => "error",
            other => other,
        }),
        _ => Value::Null,
    };
    let locations: Vec<Value> = match update.get("locations") {
        Some(Value::Array(items)) => items
            .iter()
            .filter(|item| item.is_object())
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let data = [
        ("call_id", field(update, "toolCallId").clone()),
        (
            "tool_name",
            py_or(field(update, "name"), field(update, "title")).clone(),
        ),
        ("tool_input", Value::Object(tool_input)),
        ("tool_kind", field(update, "kind").clone()),
        ("tool_status", status),
        (
            "content_blocks",
            Value::Array(normalize_acp_content_blocks(field(update, "content"), true)),
        ),
        ("locations", Value::Array(locations)),
        ("raw_output", field(update, "rawOutput").clone()),
    ];
    data.into_iter()
        .filter(|(_, value)| !is_python_empty(value))
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

fn is_python_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// Prompt capability flags `(image, audio, embeddedContext)`.
fn parse_prompt_capabilities(agent_capabilities: &Map<String, Value>) -> [bool; 3] {
    let Some(raw) = agent_capabilities
        .get("promptCapabilities")
        .and_then(Value::as_object)
    else {
        return [false; 3];
    };
    ["image", "audio", "embeddedContext"]
        .map(|key| !matches!(raw.get(key), None | Some(Value::Null | Value::Bool(false))))
}

/// `acp_content.normalize_prompt_blocks` for structured content.
pub(crate) fn normalize_prompt_blocks(
    content: &[Value],
    agent_capabilities: &Map<String, Value>,
) -> Vec<Value> {
    let capabilities = parse_prompt_capabilities(agent_capabilities);
    let mut blocks: Vec<Value> = content
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|block| normalize_prompt_block(block, capabilities))
        .collect();
    if blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": ""}));
    }
    blocks
}

fn normalize_prompt_block(
    block: &Map<String, Value>,
    [image, audio, embedded]: [bool; 3],
) -> Vec<Value> {
    let kind = field(block, "type");
    let normalized = match kind.as_str() {
        Some("text") => json!({"type": "text", "text": block_text(block)}),
        Some("attachment") => block
            .get("attachment")
            .and_then(Value::as_object)
            .and_then(prompt_resource_link)
            .unwrap_or_else(|| fallback_text("attachment", block)),
        Some("resource_link") => {
            prompt_resource_link(block).unwrap_or_else(|| fallback_text("resource link", block))
        }
        Some(media @ ("image" | "audio")) => {
            let advertised = if media == "image" { image } else { audio };
            advertised
                .then(|| prompt_media_block(media, block))
                .flatten()
                .or_else(|| prompt_resource_link(block))
                .unwrap_or_else(|| fallback_text(media, block))
        }
        Some("resource") => {
            if embedded {
                Value::Object(block.clone())
            } else {
                resource_fallback(block)
            }
        }
        _ => {
            let text = block_text(block);
            if text.is_empty() {
                let label = if truthy(kind) {
                    py_str(kind)
                } else {
                    "unknown".into()
                };
                fallback_text(&label, block)
            } else {
                json!({"type": "text", "text": text})
            }
        }
    };
    vec![normalized]
}

fn prompt_resource_link(block: &Map<String, Value>) -> Option<Value> {
    let uri = string_value(block, &["uri", "url", "content_url"])?;
    let mut link = Map::new();
    link.insert("type".into(), json!("resource_link"));
    link.insert("uri".into(), json!(uri));
    for (key, keys) in [
        ("name", &["name", "title", "filename"][..]),
        ("description", &["description"][..]),
        ("mimeType", &["mimeType", "mime_type"][..]),
    ] {
        if let Some(value) = string_value(block, keys) {
            link.insert(key.into(), json!(value));
        }
    }
    Some(Value::Object(link))
}

fn prompt_media_block(kind: &str, block: &Map<String, Value>) -> Option<Value> {
    let source = block.get("source").and_then(Value::as_object);
    let data = string_value(block, &["data"])
        .or_else(|| source.and_then(|s| string_value(s, &["data"])))?;
    let mut media = Map::new();
    media.insert("type".into(), json!(kind));
    media.insert("data".into(), json!(data));
    let mime = string_value(block, &["mimeType", "mime_type"])
        .or_else(|| source.and_then(|s| string_value(s, &["mimeType", "mime_type", "media_type"])));
    if let Some(mime) = mime {
        media.insert("mimeType".into(), json!(mime));
    }
    Some(Value::Object(media))
}

fn resource_fallback(block: &Map<String, Value>) -> Value {
    let Some(resource) = block.get("resource").and_then(Value::as_object) else {
        return fallback_text("embedded resource", block);
    };
    let uri = string_value(resource, &["uri"]);
    let text = block_text(resource);
    match (uri, text.is_empty()) {
        (Some(uri), false) => {
            json!({"type": "text", "text": format!("Attached resource {uri}:\n{text}")})
        }
        (None, false) => json!({"type": "text", "text": text}),
        (Some(uri), true) => json!({
            "type": "resource_link",
            "uri": uri,
            "name": string_value(resource, &["name"]).unwrap_or(uri),
        }),
        (None, true) => fallback_text("embedded resource", block),
    }
}

fn fallback_text(label: &str, block: &Map<String, Value>) -> Value {
    let suffix = string_value(block, &["name", "title", "uri", "url", "filename"])
        .map(|descriptor| format!(": {descriptor}"))
        .unwrap_or_default();
    json!({"type": "text", "text": format!("[Unsupported {label} content omitted{suffix}]")})
}

/// `acp_commands.normalize_available_commands`.
pub fn normalize_available_commands(commands: &Value) -> Vec<Value> {
    let Value::Array(commands) = commands else {
        return Vec::new();
    };
    commands
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|command| {
            let name = command.get("name")?.as_str()?.trim();
            let description = command.get("description")?.as_str()?.trim();
            if name.is_empty() || description.is_empty() {
                return None;
            }
            let mut payload = Map::new();
            payload.insert("name".into(), json!(name));
            payload.insert("description".into(), json!(description));
            if let Some(hint) = command
                .get("input")
                .and_then(Value::as_object)
                .and_then(|input| input.get("hint"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|hint| !hint.is_empty())
            {
                payload.insert("input".into(), json!({"hint": hint}));
            }
            Some(Value::Object(payload))
        })
        .collect()
}

const ACP_TOOL_NAME_MAP: &[(&str, &str)] = &[
    ("run_shell_command", "Bash"),
    ("RunShellCommand", "Bash"),
    ("ShellTool", "Bash"),
    ("read_file", "Read"),
    ("ReadFile", "Read"),
    ("ReadFileTool", "Read"),
    ("write_file", "Write"),
    ("WriteFile", "Write"),
    ("WriteFileTool", "Write"),
    ("edit_file", "Edit"),
    ("EditFile", "Edit"),
    ("EditFileTool", "Edit"),
    ("replace", "Edit"),
    ("Replace", "Edit"),
    ("ReplaceTool", "Edit"),
    ("GlobTool", "Glob"),
    ("glob", "Glob"),
    ("GrepTool", "Grep"),
    ("grep", "Grep"),
    ("grep_search", "Grep"),
    ("search_file_content", "Grep"),
    ("SearchText", "Grep"),
    ("list_directory", "Ls"),
    ("ListDirectory", "Ls"),
    ("ls", "Ls"),
    ("web_fetch", "Fetch"),
    ("FetchTool", "Fetch"),
    ("call_tool", "mcp__gobby__call_tool"),
    ("list_mcp_servers", "mcp__gobby__list_mcp_servers"),
    ("list_tools", "mcp__gobby__list_tools"),
    ("get_tool_schema", "mcp__gobby__get_tool_schema"),
    ("search_tools", "mcp__gobby__search_tools"),
    ("recommend_tools", "mcp__gobby__recommend_tools"),
    ("mcp_gobby_call_tool", "mcp__gobby__call_tool"),
    ("mcp_gobby_list_mcp_servers", "mcp__gobby__list_mcp_servers"),
    ("mcp_gobby_list_tools", "mcp__gobby__list_tools"),
    ("mcp_gobby_get_tool_schema", "mcp__gobby__get_tool_schema"),
    ("mcp_gobby_search_tools", "mcp__gobby__search_tools"),
    ("mcp_gobby_recommend_tools", "mcp__gobby__recommend_tools"),
    ("mcp_gobby_set_variable", "mcp__gobby__set_variable"),
    ("mcp_gobby_get_variable", "mcp__gobby__get_variable"),
    ("activate_skill", "Skill"),
    ("delegate_to_agent", "Task"),
];

/// `acp_tool_names.normalize_acp_tool_name`.
pub fn normalize_acp_tool_name(tool_name: &str) -> &str {
    ACP_TOOL_NAME_MAP
        .iter()
        .find(|(provider, _)| *provider == tool_name)
        .map_or(tool_name, |(_, canonical)| canonical)
}
