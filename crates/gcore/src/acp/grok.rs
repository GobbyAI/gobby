//! Grok provider normalization (`grok_acp_client.py:36-124`).

use serde_json::{Map, Value, json};

use super::content::{
    extract_text, field, normalize_acp_content_blocks, normalize_notification,
    normalize_tool_call_update, py_str, truthy,
};

/// Grok's `_normalize_notification`; other methods use the base normalizer.
pub(crate) fn normalize_grok_notification(raw: &Map<String, Value>) -> (String, Value) {
    let method = raw.get("method").and_then(Value::as_str).unwrap_or("");
    if !matches!(method, "session/update" | "_x.ai/session_notification") {
        return normalize_notification(raw);
    }
    let params = match raw.get("params") {
        None => Map::new(),
        Some(Value::Object(params)) => params.clone(),
        Some(_) => return (method.into(), Value::Object(raw.clone())),
    };
    let Some(Value::Object(update)) = params.get("update") else {
        return (method.into(), Value::Object(params));
    };
    let update = update.clone();
    let update_type = {
        let value = field(&update, "sessionUpdate");
        if truthy(value) {
            py_str(value)
        } else {
            String::new()
        }
    };
    let text = extract_text(field(&update, "content"));
    let message_id = field(&update, "messageId").clone();
    match update_type.as_str() {
        "agent_message_chunk" => {
            let mut data = json!({"content": text, "role": "assistant", "message_id": message_id});
            let blocks = normalize_acp_content_blocks(field(&update, "content"), false);
            if !blocks.is_empty() {
                data["content_blocks"] = Value::Array(blocks);
            }
            ("content_delta".into(), data)
        }
        "agent_thought_chunk" => (
            "thinking_delta".into(),
            json!({"content": text, "message_id": message_id}),
        ),
        "user_message_chunk" => (
            "message".into(),
            json!({"role": "user", "content": text, "message_id": message_id}),
        ),
        "tool_call" => {
            let tool_input = ["rawInput", "input"]
                .iter()
                .find_map(|key| update.get(*key))
                .map_or_else(
                    || json!({}),
                    |value| {
                        if value.is_object() {
                            value.clone()
                        } else {
                            json!({})
                        }
                    },
                );
            let title = field(&update, "title");
            let tool_name = if truthy(title) {
                title
            } else {
                field(&update, "name")
            };
            let mut data = json!({
                "call_id": field(&update, "toolCallId"),
                "tool_name": tool_name,
                "tool_input": tool_input,
            });
            if let Some(name) = field(&update, "name")
                .as_str()
                .filter(|name| !name.is_empty())
            {
                data["reported_tool_name"] = name.into();
            }
            let success = match field(&update, "status").as_str() {
                Some("completed") => Some(true),
                Some("failed") => Some(false),
                _ => None,
            };
            if let Some(success) = success {
                data["success"] = success.into();
            }
            ("tool_call".into(), with_tool_metadata(data, &update))
        }
        "tool_call_update" => match tool_update_result(&update) {
            Some(result) => {
                let error = field(&result, "error").clone();
                (
                    "tool_result".into(),
                    with_tool_metadata(
                        json!({
                            "call_id": field(&update, "toolCallId"),
                            "success": !truthy(&error),
                            "result": result,
                            "error": error,
                        }),
                        &update,
                    ),
                )
            }
            None => (
                "tool_update".into(),
                with_tool_metadata(Value::Object(update.clone()), &update),
            ),
        },
        "tool_call_delta_chunk" => ("tool_call_delta".into(), Value::Object(update)),
        "" => (method.into(), Value::Object(update)),
        other => (other.into(), Value::Object(update)),
    }
}

fn with_tool_metadata(mut data: Value, update: &Map<String, Value>) -> Value {
    let mut metadata = normalize_tool_call_update(update);
    if let Some(Value::Array(blocks)) = metadata.get_mut("content_blocks") {
        // Grok's legacy untyped text wrappers are already carried in result.output and raw.
        blocks.retain(|block| block["type"] != "unknown" || !block["raw"]["type"].is_null());
    }
    for key in ["tool_status", "tool_kind", "content_blocks", "locations"] {
        if let Some(value) = metadata.remove(key).filter(truthy)
            && let Some(fields) = data.as_object_mut()
        {
            fields.entry(key.to_owned()).or_insert(value);
        }
    }
    data
}

fn tool_update_result(update: &Map<String, Value>) -> Option<Map<String, Value>> {
    let Value::Array(content) = field(update, "content") else {
        return None;
    };
    let parts: Vec<&str> = content
        .iter()
        .filter_map(|item| item.get("content")?.as_object()?.get("text")?.as_str())
        .filter(|text| !text.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut result = Map::new();
    result.insert("output".into(), json!(parts.join("\n")));
    result.insert("raw".into(), Value::Object(update.clone()));
    Some(result)
}
