use chrono::{DateTime, NaiveDateTime, Utc};
use gobby_core::admission::py_strip;
use gobby_core::json::{PYTHON, Style};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::parser::{
    ParserContext, dump_json, format_timestamp, integer, message, text, truthy, unknown_content,
};
use super::protocol::{ParseEvent, ParsedMessage, TokenUsage, TranscriptRecord};

pub(super) fn parse(raw: &Map<String, Value>, context: &ParserContext, event: &mut ParseEvent) {
    if let Some(record) = parse_message(raw, context, event.parsed_index) {
        event.records.push(TranscriptRecord::Message(record));
    }
}

fn parse_message(
    raw: &Map<String, Value>,
    context: &ParserContext,
    index: usize,
) -> Option<ParsedMessage> {
    let params = raw.get("params").and_then(Value::as_object);
    let update = params
        .and_then(|params| params.get("update")?.as_object())
        .or_else(|| raw.get("update")?.as_object())?;
    let update_type = first_text(update, &["sessionUpdate", "type"]).unwrap_or("<missing>");
    let timestamp = ["timestamp", "createdAt", "created_at"]
        .into_iter()
        .find_map(|key| raw.get(key).and_then(timestamp))
        .unwrap_or_else(|| context.timestamp(None));
    let content = extract_text(update.get("content"));
    let make =
        |role, content_type, content| message(index, role, content_type, content, &timestamp, raw);
    let message_id = |key| {
        let prefix = context
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or("grok");
        let base = format!("{prefix}:grok:{index}");
        match first_text(update, &[key]) {
            Some(id) => format!("{base}:{id}"),
            None => base,
        }
    };

    let mut record = match update_type {
        "retry_state"
        | "compaction_checkpoint"
        | "task_backgrounded"
        | "current_mode_update"
        | "hook_annotation" => return None,
        "turn_completed" => {
            let mut record = make("assistant", "turn_completed", String::new());
            record.message_id = Some(message_id("prompt_id"));
            record.usage = turn_usage(update);
            record
        }
        "auto_compact_completed" => {
            let tokens = count(update.get("tokens_after"));
            if tokens == 0 {
                return None;
            }
            let mut record = make("assistant", "usage", String::new());
            record.message_id = Some(message_id("messageId"));
            record.context_used_tokens = Some(tokens);
            record.context_epoch_reset = true;
            record
        }
        "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
            let (role, kind) = match update_type {
                "user_message_chunk" => ("user", "text"),
                "agent_thought_chunk" => ("assistant", "thinking"),
                _ => ("assistant", "text"),
            };
            let mut record = make(role, kind, content);
            record.message_id = Some(message_id("messageId"));
            record
        }
        "tool_call" => {
            let name = first_text(update, &["title", "name"]).unwrap_or("tool");
            let mut record = make("assistant", "tool_use", format!("Tool call: {name}"));
            record.tool_name = Some(name.into());
            record.tool_use_id = Some(tool_id(update, "toolCallId", index, name));
            record.tool_input = Some(match first_value(update, &["rawInput", "input"]) {
                Some(Value::Object(input)) => input.clone(),
                Some(input) => Map::from_iter([("input".into(), input.clone())]),
                None => Map::new(),
            });
            record
        }
        "tool_call_update" => {
            let status = text(update, "status")?;
            if !matches!(status, "completed" | "failed") {
                return None;
            }
            let mut record = make("tool", "tool_result", content.clone());
            record.tool_use_id = Some(tool_id(update, "toolCallId", index, "tool"));
            record.tool_result = json!({
                "output": content,
                "error": update.get("error"),
                "status": status,
                "raw": update,
            })
            .as_object()
            .cloned();
            record
        }
        "task_completed" => {
            let snapshot = update.get("task_snapshot")?.as_object()?;
            if !snapshot.get("completed")?.as_bool()? {
                return None;
            }
            let id = text(snapshot, "task_id").filter(|id| !py_strip(id).is_empty())?;
            let exit_code = snapshot.get("exit_code")?.as_i64()?;
            let output = text(snapshot, "output").unwrap_or_default();
            let mut record = make("tool", "tool_result", output.into());
            record.tool_use_id = Some(id.into());
            record.tool_result = json!({"output": output, "exit_code": exit_code})
                .as_object()
                .cloned();
            record
        }
        "hook_execution" => {
            let name = first_text(update, &["hook", "hookName"]).unwrap_or("hook");
            let output = if content.is_empty() {
                dump_json(
                    &Value::Object(update.clone()),
                    Style {
                        sort_keys: true,
                        ..PYTHON
                    },
                )
            } else {
                content
            };
            let mut record = make("tool", "tool_result", output.clone());
            record.tool_name = Some(name.into());
            record.tool_use_id = Some(tool_id(update, "id", index, name));
            record.tool_result = json!({"output": output, "raw": update})
                .as_object()
                .cloned();
            record
        }
        _ => {
            let content = unknown_content(update_type, update);
            let mut record = message(index, "assistant", update_type, content, &timestamp, update);
            record.message_id = Some(message_id("messageId"));
            record.usage = usage(update);
            return Some(record);
        }
    };
    if !matches!(update_type, "turn_completed" | "auto_compact_completed") {
        record.usage = usage(update);
    }
    let meta = params.and_then(|params| params.get("_meta")?.as_object());
    record.model = [meta, update.get("_meta").and_then(Value::as_object)]
        .into_iter()
        .flatten()
        .find_map(|meta| {
            text(meta, "modelId")
                .map(py_strip)
                .filter(|model| !model.is_empty())
        })
        .map(str::to_owned);
    if record.context_used_tokens.is_none() {
        let tokens = count(meta.and_then(|meta| meta.get("totalTokens")));
        record.context_used_tokens = (tokens > 0).then_some(tokens);
    }
    Some(record)
}

fn first_value<'a>(raw: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| raw.get(*key).filter(|value| truthy(value)))
}

fn first_text<'a>(raw: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    first_value(raw, keys)?.as_str()
}

fn tool_id(raw: &Map<String, Value>, key: &str, index: usize, name: &str) -> String {
    first_value(raw, &[key]).map_or_else(
        || {
            let digest = format!("{:x}", Sha256::digest(format!("grok|{index}|{name}")));
            format!("grok-tu-{}", &digest[..16])
        },
        |value| {
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned)
        },
    )
}

pub(super) fn extract_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(object)) => {
            text(object, "text").map_or_else(|| extract_text(object.get("content")), str::to_owned)
        }
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| extract_text(Some(item)))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn count(value: Option<&Value>) -> i64 {
    value
        .filter(|value| !value.is_boolean())
        .and_then(integer)
        .unwrap_or_default()
        .max(0)
}

fn nonempty_usage(usage: TokenUsage) -> Option<TokenUsage> {
    (usage != TokenUsage::default()).then_some(usage)
}

fn turn_usage(update: &Map<String, Value>) -> Option<TokenUsage> {
    let usage = update.get("usage")?.as_object()?;
    let read = count(usage.get("cachedReadTokens"));
    let creation = count(usage.get("cacheCreationTokens"));
    nonempty_usage(TokenUsage {
        input_tokens: count(usage.get("inputTokens"))
            .saturating_sub(read)
            .saturating_sub(creation)
            .max(0),
        output_tokens: count(usage.get("outputTokens")),
        cache_read_tokens: read,
        cache_creation_tokens: creation,
    })
}

fn usage(update: &Map<String, Value>) -> Option<TokenUsage> {
    const DETAILS: &[&str] = &[
        "input_token_details",
        "inputTokenDetails",
        "input_tokens_details",
        "inputTokensDetails",
        "prompt_token_details",
        "promptTokenDetails",
        "prompt_tokens_details",
        "promptTokensDetails",
    ];
    const READ: &[&str] = &[
        "cache_read_tokens",
        "cacheReadTokens",
        "cached_input_tokens",
        "cachedInputTokens",
    ];
    const CREATION: &[&str] = &[
        "cache_creation_tokens",
        "cacheCreationTokens",
        "cache_creation_input_tokens",
        "cacheCreationInputTokens",
    ];
    let usage = first_value(update, &["usage", "tokenUsage", "token_usage"])
        .and_then(Value::as_object)
        .unwrap_or(update);
    let details = |keys: &[&str]| {
        DETAILS
            .iter()
            .filter_map(|key| usage.get(*key)?.as_object())
            .flat_map(|detail| keys.iter().map(|key| count(detail.get(*key))))
            .fold(0_i64, i64::saturating_add)
    };
    let read_details = [READ, &["cached_tokens", "cachedTokens"]].concat();
    let read = count(first_value(usage, READ)).saturating_add(details(&read_details));
    let creation_details = [
        "cache_creation_input_token_details",
        "cacheCreationInputTokenDetails",
        "cache_creation_input_tokens_details",
        "cacheCreationInputTokensDetails",
    ]
    .into_iter()
    .filter_map(|key| usage.get(key)?.as_object())
    .flat_map(Map::values)
    .map(|value| count(Some(value)))
    .fold(0_i64, i64::saturating_add);
    let creation = count(first_value(usage, CREATION))
        .saturating_add(details(CREATION))
        .saturating_add(creation_details);
    let input = count(first_value(
        usage,
        &[
            "input_tokens",
            "inputTokens",
            "prompt_tokens",
            "promptTokens",
        ],
    ));
    nonempty_usage(TokenUsage {
        input_tokens: input.saturating_sub(read).saturating_sub(creation).max(0),
        output_tokens: count(first_value(
            usage,
            &[
                "output_tokens",
                "outputTokens",
                "completion_tokens",
                "completionTokens",
            ],
        )),
        cache_creation_tokens: creation,
        cache_read_tokens: read,
    })
}

fn timestamp(value: &Value) -> Option<String> {
    if let Some(value) = value.as_str() {
        return DateTime::parse_from_rfc3339(value)
            .map(format_timestamp)
            .or_else(|_| {
                NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
                    .map(|value| format_timestamp(value.and_utc()))
            })
            .ok();
    }
    let mut seconds = value.as_f64()?;
    if seconds >= 1_000_000_000_000.0 {
        seconds /= 1000.0;
    }
    let micros = (seconds * 1_000_000.0).round_ties_even();
    DateTime::<Utc>::from_timestamp_micros(micros as i64).map(format_timestamp)
}
