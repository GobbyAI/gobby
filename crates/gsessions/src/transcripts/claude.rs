use gobby_core::admission::py_strip;
use serde_json::{Map, Value, json};

use super::claude_records::{MessageBuilder, expand, py_string};
use super::parser::{ParserContext, dump_json, integer, message, text, truthy};
use super::protocol::{ParseEvent, TokenUsage, TranscriptRecord};

pub(super) fn parse(raw: &Map<String, Value>, context: &ParserContext, event: &mut ParseEvent) {
    if ["isCompactSummary", "isMeta"]
        .into_iter()
        .any(|key| raw.get(key).and_then(Value::as_bool) == Some(true))
    {
        return;
    }
    let index = event.parsed_index;
    let timestamp = context.timestamp(text(raw, "timestamp"));
    let payload = raw.get("message").and_then(Value::as_object);
    let usage = raw
        .get("usage")
        .filter(|value| truthy(value))
        .or_else(|| payload?.get("usage"))
        .and_then(Value::as_object)
        .filter(|usage| !usage.is_empty());
    let model = match payload {
        Some(payload) => text(payload, "model"),
        None => text(raw, "fallbackModel"),
    };
    let id = payload
        .and_then(|payload| text(payload, "id"))
        .map(py_strip)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .or_else(|| context.message_id("claude", index))
        .unwrap_or_else(|| format!("claude:{index}"));
    let builder = MessageBuilder {
        index,
        raw,
        timestamp: &timestamp,
        usage: usage.map(token_usage),
        model,
        message_id: &id,
        context_used_tokens: usage.and_then(occupancy),
    };

    let kind = raw
        .get("type")
        .map_or_else(|| "unknown".to_owned(), py_string);
    let records = match kind.as_str() {
        "user" => {
            let empty = Value::String(String::new());
            expand(
                &builder,
                payload
                    .and_then(|payload| payload.get("content"))
                    .unwrap_or(&empty),
                "user",
            )
        }
        "agent" | "assistant" => {
            let empty = Value::Array(Vec::new());
            expand(
                &builder,
                payload
                    .and_then(|payload| payload.get("content"))
                    .unwrap_or(&empty),
                "assistant",
            )
        }
        "tool_result" => {
            let result = raw.get("result").unwrap_or(&Value::Null);
            let mut record = builder.make("tool", "tool_result", py_string(result));
            record.tool_name = text(raw, "tool_name").map(str::to_owned);
            record.tool_use_id = text(raw, "tool_use_id").map(str::to_owned);
            record.tool_result = result.as_object().cloned();
            vec![record]
        }
        "system" => {
            let record = match text(raw, "subtype") {
                Some("compact_boundary") => {
                    let metadata = raw.get("compactMetadata").and_then(Value::as_object);
                    let mut content = display_value(raw.get("content"), "Conversation compacted");
                    if let Some(trigger) = metadata
                        .and_then(|meta| meta.get("trigger"))
                        .filter(|value| truthy(value))
                    {
                        content.push_str(&format!(" ({})", py_string(trigger)));
                    }
                    let mut record = builder.make("system", "compaction_summary", content);
                    record.tool_use_id = text(raw, "uuid").map(str::to_owned);
                    record.context_used_tokens = metadata
                        .and_then(|meta| meta.get("postTokens")?.as_i64())
                        .filter(|tokens| *tokens > 0);
                    record
                }
                Some("api_error") => {
                    let error = raw.get("error");
                    let error = match error {
                        Some(Value::Object(error)) => error
                            .get("formatted")
                            .filter(|value| truthy(value))
                            .or_else(|| error.get("message")),
                        _ => error,
                    };
                    builder.make("system", "text", display_value(error, "API error"))
                }
                Some("model_refusal_fallback") => builder.make(
                    "system",
                    "text",
                    display_value(raw.get("content"), "Model refusal fallback"),
                ),
                _ => return,
            };
            vec![record]
        }
        "ai-title" => {
            let Some(title) = text(raw, "aiTitle").filter(|title| !py_strip(title).is_empty())
            else {
                return;
            };
            vec![builder.make("system", "session_title", title)]
        }
        "attachment" => {
            let Some(attachment) = raw.get("attachment").and_then(Value::as_object) else {
                return;
            };
            let record = match text(attachment, "type") {
                Some("hook_blocking_error") => {
                    let detail = attachment
                        .get("blockingError")
                        .and_then(|error| error.get("blockingError")?.as_str())
                        .filter(|detail| !detail.is_empty())
                        .unwrap_or("Claude Code hook blocked this tool call.");
                    let mut record = builder.make("tool", "tool_result", detail);
                    record.tool_name = text(attachment, "hookName").map(str::to_owned);
                    record.tool_use_id = text(attachment, "toolUseID").map(str::to_owned);
                    record.tool_result = json!({"content": detail, "is_error": true})
                        .as_object()
                        .cloned();
                    record
                }
                Some("queued_command") => {
                    let Some(prompt) =
                        text(attachment, "prompt").filter(|prompt| !py_strip(prompt).is_empty())
                    else {
                        return;
                    };
                    builder.make("user", "text", prompt)
                }
                _ => return,
            };
            vec![record]
        }
        "queue-operation"
        | "last-prompt"
        | "agent-name"
        | "mode"
        | "permission-mode"
        | "pr-link"
        | "frame-link"
        | "started"
        | "result"
        | "worktree-state"
        | "fork-context-ref"
        | "summary"
        | "file-history-snapshot"
        | "custom-title"
        | "atis-latch"
        | "cost-state"
        | "api-request"
        | "call-started" => return,
        _ => {
            let session = context
                .session_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .unwrap_or("unknown");
            // The record can hold anything a user typed: log its type name and size only. A type
            // that is not a string is content too.
            let name = text(raw, "type")
                .filter(|name| !name.is_empty())
                .unwrap_or("<missing>");
            let size = dump_json(&Value::Object(raw.clone()), gobby_core::json::PYTHON).len();
            let now = context.timestamp(None);
            tracing::info!(target: "gobby.parser_error.claude", "[{now}] line:{index} session:{session} — Unknown block type: {name} ({size} bytes)");
            let label = raw
                .get("type")
                .filter(|value| !truthy(value))
                .map_or(kind.as_str(), |_| "<missing>");
            vec![message(
                index,
                "system",
                "unmodeled_record",
                label,
                &timestamp,
                raw,
            )]
        }
    };
    event
        .records
        .extend(records.into_iter().map(TranscriptRecord::Message));
}

fn display_value(value: Option<&Value>, fallback: &str) -> String {
    value
        .filter(|value| truthy(value))
        .map_or_else(|| fallback.to_owned(), py_string)
}

fn token_usage(usage: &Map<String, Value>) -> TokenUsage {
    let count = |first, fallback| {
        usage
            .get(first)
            .or_else(|| usage.get(fallback))
            .and_then(integer)
            .unwrap_or_default()
    };
    TokenUsage {
        input_tokens: count("input_tokens", "inputTokens"),
        output_tokens: count("output_tokens", "outputTokens"),
        cache_creation_tokens: count("cache_creation_input_tokens", "cacheCreationInputTokens"),
        cache_read_tokens: count("cache_read_input_tokens", "cacheReadInputTokens"),
    }
}

fn occupancy(usage: &Map<String, Value>) -> Option<i64> {
    let iterations = usage.get("iterations")?.as_array()?;
    if iterations.len() < 2 {
        return None;
    }
    let latest = iterations
        .iter()
        .rev()
        .filter_map(Value::as_object)
        .find(|iteration| text(iteration, "type") == Some("message"))?;
    [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .into_iter()
    .try_fold(0_i64, |total, key| {
        let value = latest.get(key).map_or(Some(0), Value::as_i64)?;
        (value >= 0).then(|| total.saturating_add(value))
    })
}
