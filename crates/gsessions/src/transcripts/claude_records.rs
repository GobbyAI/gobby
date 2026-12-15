use gobby_core::admission::py_strip;
use serde_json::{Map, Value, json};

use super::parser::{message, text, truthy, unknown_content};
use super::protocol::{ParsedMessage, TokenUsage};

pub(super) struct MessageBuilder<'a> {
    pub index: usize,
    pub raw: &'a Map<String, Value>,
    pub timestamp: &'a str,
    pub usage: Option<TokenUsage>,
    pub model: Option<&'a str>,
    pub message_id: &'a str,
    pub context_used_tokens: Option<i64>,
}

impl MessageBuilder<'_> {
    pub(super) fn make(&self, role: &str, kind: &str, content: impl Into<Value>) -> ParsedMessage {
        let mut record = message(self.index, role, kind, content, self.timestamp, self.raw);
        record.usage = self.usage;
        record.model = self.model.map(str::to_owned);
        record.message_id = Some(self.message_id.into());
        record.context_used_tokens = self.context_used_tokens;
        record
    }
}

pub(super) fn expand(
    builder: &MessageBuilder<'_>,
    content: &Value,
    role: &str,
) -> Vec<ParsedMessage> {
    let Value::Array(blocks) = content else {
        return vec![builder.make(role, "text", py_string(content))];
    };
    let mut records = Vec::new();
    let mut strings = Vec::new();
    let mut thoughts = Vec::new();
    for block in blocks.iter().filter_map(Value::as_object) {
        let kind = text(block, "type")
            .filter(|kind| !kind.is_empty())
            .unwrap_or("<missing>");
        match (role, kind) {
            (_, "text") => strings.push(text(block, "text").unwrap_or_default()),
            (_, "image" | "document") => {
                flush(&mut records, &mut strings, builder, role, "text", " ");
                records.push(builder.make(role, kind, media(block, kind)));
            }
            ("user", "tool_result") => {
                flush(&mut records, &mut strings, builder, role, "text", " ");
                let content = result_content(block);
                let mut record = builder.make(role, kind, content.clone());
                record.tool_result = json!({
                    "content": content,
                    "is_error": block.get("is_error").cloned().unwrap_or(Value::Bool(false)),
                })
                .as_object()
                .cloned();
                record.tool_use_id = text(block, "tool_use_id").map(str::to_owned);
                records.push(record);
            }
            ("assistant", "tool_use") => {
                flush(&mut records, &mut strings, builder, role, "text", " ");
                let mut record = builder.make(role, kind, "");
                record.tool_name = text(block, "name").map(str::to_owned);
                record.tool_input = block.get("input").and_then(Value::as_object).cloned();
                record.tool_use_id = text(block, "id").map(str::to_owned);
                records.push(record);
            }
            ("assistant", "thinking") => {
                if let Some(thought) =
                    text(block, "thinking").filter(|thought| !py_strip(thought).is_empty())
                {
                    thoughts.push(thought);
                }
            }
            ("assistant", "fallback") => {
                let model = |key| {
                    block
                        .get(key)
                        .and_then(Value::as_object)
                        .and_then(|model| text(model, "model"))
                        .filter(|model| !model.is_empty())
                        .unwrap_or("unknown")
                };
                records.push(builder.make(
                    "system",
                    "text",
                    format!("Model fallback: {} -> {}", model("from"), model("to")),
                ));
            }
            _ => {
                flush(&mut records, &mut strings, builder, role, "text", " ");
                flush(
                    &mut records,
                    &mut thoughts,
                    builder,
                    "assistant",
                    "thinking",
                    "\n",
                );
                let mut record = builder.make(role, kind, unknown_content(kind, block));
                record.raw_json = block.clone();
                records.push(record);
            }
        }
    }
    flush(&mut records, &mut strings, builder, role, "text", " ");
    flush(
        &mut records,
        &mut thoughts,
        builder,
        "assistant",
        "thinking",
        "\n",
    );
    records
}

fn flush(
    records: &mut Vec<ParsedMessage>,
    parts: &mut Vec<&str>,
    builder: &MessageBuilder<'_>,
    role: &str,
    kind: &str,
    separator: &str,
) {
    if !parts.is_empty() {
        records.push(builder.make(role, kind, parts.join(separator)));
        parts.clear();
    }
}

fn media(block: &Map<String, Value>, kind: &str) -> Value {
    let mut source = match block.get("source").filter(|value| truthy(value)) {
        Some(Value::Object(source)) => source.clone(),
        raw => Map::from_iter([(
            "data".into(),
            raw.map_or_else(String::new, py_string).into(),
        )]),
    };
    if kind == "document"
        && let Some(title) = text(block, "title").filter(|title| !title.is_empty())
    {
        source.entry("name").or_insert_with(|| title.into());
    }
    Value::Object(source)
}

fn result_content(block: &Map<String, Value>) -> String {
    let Some(content) = block.get("content") else {
        return String::new();
    };
    if let Some(items) = content.as_array() {
        let parts: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.as_str()),
                Value::Object(block) if text(block, "type") == Some("text") => {
                    Some(text(block, "text").unwrap_or_default())
                }
                _ => None,
            })
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    py_string(content)
}

pub(super) fn py_string(value: &Value) -> String {
    if let Value::String(text) = value {
        return text.clone();
    }
    py_repr(value)
}

pub(super) fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(text) => {
            let quote = if text.contains('\'') && !text.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut escaped = String::new();
            escaped.push(quote);
            for character in text.chars() {
                match character {
                    '\n' => escaped.push_str("\\n"),
                    '\r' => escaped.push_str("\\r"),
                    '\t' => escaped.push_str("\\t"),
                    character if character == quote || character == '\\' => {
                        escaped.push('\\');
                        escaped.push(character);
                    }
                    character if character.is_control() => {
                        escaped.push_str(&format!("\\x{:02x}", character as u32));
                    }
                    character => escaped.push(character),
                }
            }
            escaped.push(quote);
            escaped
        }
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(key, value)| format!(
                    "{}: {}",
                    py_repr(&Value::from(key.as_str())),
                    py_repr(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Number(value) if value.is_f64() => value
            .as_f64()
            .map_or_else(|| value.to_string(), gobby_core::json::python_float_repr),
        Value::Number(value) => value.to_string(),
    }
}
