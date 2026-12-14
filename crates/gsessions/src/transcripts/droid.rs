use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::path::Path;
use std::sync::LazyLock;

use gobby_core::admission::py_strip;
use gobby_core::json::CANONICAL;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::parser::{
    ParserContext, byte_lines, dump_json, message, observed_reasoning_effort, parse_decimal,
    read_tail, text, truthy, unknown_content,
};
use super::protocol::{ParseEvent, ParsedAdjustment, TokenUsage, TranscriptRecord};
use super::raw_read::TranscriptFile;

const LIFECYCLE_TAIL_BYTES: u64 = 262_144;
const TOOL_ID_KEYS: &[&str] = &[
    "id",
    "tool_call_id",
    "toolCallId",
    "tool_use_id",
    "toolUseId",
];
const TURN_ID_KEYS: &[&str] = &["prompt_id", "promptId", "turn_id", "turnId"];

fn tail_records(reader: &mut (impl Read + Seek)) -> Vec<Value> {
    let Ok((start, bytes)) = read_tail(reader, LIFECYCLE_TAIL_BYTES) else {
        return Vec::new();
    };
    let mut tail = bytes.as_slice();
    if start != 0 {
        let Some(newline) = tail.iter().position(|byte| *byte == b'\n') else {
            return Vec::new();
        };
        tail = &tail[newline + 1..];
    }
    byte_lines(tail)
        .filter_map(|line| serde_json::from_str::<Value>(std::str::from_utf8(line).ok()?).ok())
        .filter(Value::is_object)
        .collect()
}

fn nested_identifier_matches(value: &Value, keys: &[&str], expected: &str) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, item)| {
            (keys.contains(&key.as_str()) && item.as_str() == Some(expected))
                || nested_identifier_matches(item, keys, expected)
        }),
        Value::Array(items) => items
            .iter()
            .any(|item| nested_identifier_matches(item, keys, expected)),
        _ => false,
    }
}

fn field<'a>(record: &'a Value, key: &str, fallback: &str) -> Option<&'a str> {
    record.get(key).or_else(|| record.get(fallback))?.as_str()
}

fn record_lineage<'a>(records: &'a [Value], notification: &'a str) -> HashSet<&'a str> {
    let by_id: HashMap<_, _> = records
        .iter()
        .filter_map(|record| Some((record.get("id")?.as_str()?, record)))
        .collect();
    let mut lineage = HashSet::new();
    let mut current = Some(notification);
    while let Some(id) = current.filter(|id| !id.is_empty() && lineage.insert(*id)) {
        current = by_id
            .get(id)
            .and_then(|record| field(record, "parentId", "parent_id"));
    }
    lineage
}

pub fn droid_transcript_has_tool_id(reader: &mut (impl Read + Seek), tool_id: &str) -> bool {
    !tool_id.is_empty()
        && tail_records(reader)
            .iter()
            .any(|record| nested_identifier_matches(record, TOOL_ID_KEYS, tool_id))
}

pub fn droid_transcript_confirms_turn_cancellation(
    reader: &mut (impl Read + Seek),
    provider_turn_key: Option<&str>,
    notification_message_id: Option<&str>,
) -> bool {
    let records = tail_records(reader);
    let turn_key = provider_turn_key.filter(|id| !id.is_empty());
    let lineage = notification_message_id
        .filter(|id| !id.is_empty() && turn_key.is_none())
        .map(|id| record_lineage(&records, id));
    records.iter().rev().any(|record| {
        let cancelled =
            match field(record, "type", "event_type") {
                Some("turn_cancelled" | "turn_canceled" | "turn_interrupted") => true,
                Some("agent_turn_outcome") => record
                    .get("reason")
                    .and_then(Value::as_str)
                    .is_some_and(|reason| {
                        matches!(
                            reason.to_lowercase().replace('ſ', "s").as_str(),
                            "cancelled" | "canceled" | "interrupted" | "user_interrupt"
                        )
                    }),
                _ => false,
            };
        cancelled
            && match (turn_key, &lineage) {
                (Some(id), _) => nested_identifier_matches(record, TURN_ID_KEYS, id),
                (None, Some(lineage)) => {
                    field(record, "turnId", "turn_id").is_some_and(|id| lineage.contains(id))
                }
                (None, None) => true,
            }
    })
}

static INJECTED_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<system-reminder>.*?</system-reminder>|<command-name>.*?</command-name>|<command-message>.*?</command-message>")
        .expect("valid Droid injected-block pattern")
});

pub(super) fn strip_injected_blocks(text: &str) -> String {
    py_strip(&INJECTED_BLOCK.replace_all(text, "")).into()
}

#[derive(Default)]
pub(super) struct Parser {
    usage: Option<TokenUsage>,
    context_used: Option<i64>,
    model: Option<String>,
    effort: Option<String>,
    last_emitted_usage: Option<TokenUsage>,
    last_assistant_index: Option<usize>,
}

impl Parser {
    pub(super) fn start(&mut self, context: &ParserContext) {
        self.last_assistant_index = None;
        if let Some(file) = context.file() {
            let sidecar = read_sidecar(file, &file.path.with_extension("settings.json"));
            self.usage = sidecar.as_ref().and_then(sidecar_usage);
            self.context_used = sidecar
                .as_ref()
                .and_then(|sidecar| sidecar.get("lastCallTokenUsage")?.as_object())
                .map(|usage| {
                    ["inputTokens", "cacheReadTokens", "cacheCreationTokens"]
                        .into_iter()
                        .map(|key| count(usage.get(key)))
                        .fold(0_i64, i64::saturating_add)
                })
                .filter(|&count| count != 0);
            self.model = sidecar
                .as_ref()
                .and_then(|sidecar| text(sidecar, "model"))
                .map(str::to_owned);
            self.effort = sidecar.as_ref().and_then(observed_reasoning_effort);
        }
    }

    pub(super) fn parse(
        &mut self,
        raw: &Map<String, Value>,
        context: &ParserContext,
        event: &mut ParseEvent,
    ) {
        let timestamp = context.timestamp(text(raw, "timestamp"));
        let index = event.parsed_index;
        let message_id = text(raw, "id")
            .filter(|id| !py_strip(id).is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let session = context
                    .session_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .unwrap_or("droid");
                format!("{session}:droid:{index}")
            });
        let make = |role: &str, kind: &str, content, envelope| {
            let mut record = message(index, role, kind, content, &timestamp, envelope);
            record.message_id = Some(message_id.clone());
            record.model = self.model.clone();
            if matches!(text(raw, "type"), Some("message" | "session_start")) {
                record.reasoning_effort = self.effort.clone();
            }
            record
        };
        match text(raw, "type") {
            Some("session_start") => {
                if self.last_emitted_usage.is_none() {
                    self.last_emitted_usage = context.file().and_then(|file| {
                        let parent = py_strip(text(raw, "parent")?);
                        if parent.is_empty() || parent.contains('/') {
                            return None;
                        }
                        let parent = read_sidecar(
                            file,
                            &file.path.with_file_name(format!("{parent}.settings.json")),
                        )?;
                        sidecar_usage(&parent)
                    });
                }
                if let Some(title) = text(raw, "title").filter(|title| !py_strip(title).is_empty())
                {
                    let record = make("system", "session_title", Value::from(title), raw);
                    event.records.push(TranscriptRecord::Message(record));
                }
            }
            Some("todo_state") => {
                let todos = raw
                    .get("todos")
                    .filter(|value| value.is_array())
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let identity = dump_json(
                    &json!({"session_id": context.session_id.as_deref().unwrap_or_default(), "todos": todos}),
                    CANONICAL,
                );
                let digest = format!("{:x}", Sha256::digest(identity));
                let id = format!("droid-todo-state-{}", &digest[..16]);
                let mut call = make("assistant", "tool_use", Value::from(""), raw);
                call.tool_name = Some("TodoWrite".into());
                call.tool_input = json!({"todos": todos}).as_object().cloned();
                call.tool_use_id = Some(id.clone());
                let mut result = make("tool", "tool_result", Value::from(""), raw);
                result.tool_result = json!({"todos": todos, "source": "todo_state"})
                    .as_object()
                    .cloned();
                result.tool_use_id = Some(id);
                event.records.extend([
                    TranscriptRecord::Message(call),
                    TranscriptRecord::Message(result),
                ]);
            }
            Some("message") => {
                let Some(payload) = raw.get("message").and_then(Value::as_object) else {
                    return;
                };
                let role = text(payload, "role").unwrap_or("unknown");
                for block in payload
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_object)
                {
                    let kind = block_kind(block);
                    let record = match kind.as_str() {
                        "text" | "thinking" => {
                            let Some(content) = text(block, &kind) else {
                                continue;
                            };
                            let content = if kind == "text" && role == "user" {
                                strip_injected_blocks(content)
                            } else {
                                content.into()
                            };
                            if content.is_empty()
                                || (kind == "thinking" && py_strip(&content).is_empty())
                            {
                                continue;
                            }
                            make(role, &kind, content.into(), raw)
                        }
                        "tool_use" => {
                            let mut record = make(role, &kind, Value::from(""), raw);
                            record.tool_name = text(block, "name").map(str::to_owned);
                            record.tool_input = Some(
                                block
                                    .get("input")
                                    .and_then(Value::as_object)
                                    .cloned()
                                    .unwrap_or_default(),
                            );
                            record.tool_use_id = text(block, "id").map(str::to_owned);
                            record
                        }
                        "tool_result" => {
                            let mut record = make(role, &kind, Value::from(""), raw);
                            record.tool_result = json!({
                                "content": block.get("content"),
                                "is_error": block.get("is_error").is_some_and(truthy),
                            })
                            .as_object()
                            .cloned();
                            record.tool_use_id = text(block, "tool_use_id").map(str::to_owned);
                            record
                        }
                        _ => make(role, &kind, unknown_content(&kind, block).into(), block),
                    };
                    event.records.push(TranscriptRecord::Message(record));
                }
            }
            _ => {
                let kind = block_kind(raw);
                event.records.push(TranscriptRecord::Message(make(
                    "assistant",
                    &kind,
                    unknown_content(&kind, raw).into(),
                    raw,
                )));
            }
        }
        self.last_assistant_index = event
            .records
            .iter()
            .enumerate()
            .rev()
            .find_map(|(offset, record)| match record {
                TranscriptRecord::Message(record)
                    if record.role == "assistant"
                        && text(&record.raw_json, "type") != Some("todo_state") =>
                {
                    Some(index.saturating_add(offset))
                }
                _ => None,
            })
            .or(self.last_assistant_index);
    }

    pub(super) fn finalize(&mut self) -> Vec<ParsedAdjustment> {
        let (Some(usage), Some(index)) = (self.usage, self.last_assistant_index) else {
            return Vec::new();
        };
        let previous = self.last_emitted_usage.replace(usage);
        let delta = previous.map_or(usage, |previous| {
            let subtract = |current: i64, previous| current.saturating_sub(previous).max(0);
            TokenUsage {
                input_tokens: subtract(usage.input_tokens, previous.input_tokens),
                output_tokens: subtract(usage.output_tokens, previous.output_tokens),
                cache_creation_tokens: subtract(
                    usage.cache_creation_tokens,
                    previous.cache_creation_tokens,
                ),
                cache_read_tokens: subtract(usage.cache_read_tokens, previous.cache_read_tokens),
            }
        });
        if delta == TokenUsage::default() {
            return Vec::new();
        }
        let mut adjustments = vec![ParsedAdjustment {
            parsed_index: index,
            field: "usage".into(),
            value: json!(delta),
        }];
        if let Some(tokens) = self.context_used {
            adjustments.push(ParsedAdjustment {
                parsed_index: index,
                field: "context_used_tokens".into(),
                value: json!(tokens),
            });
        }
        adjustments
    }

    pub(super) fn snapshot_state(&self) -> Value {
        self.last_emitted_usage
            .map_or_else(|| json!({}), |usage| json!({"last_emitted_usage": usage}))
    }

    pub(super) fn hydrate_state(&mut self, state: &Value) {
        self.last_emitted_usage = state
            .get("last_emitted_usage")
            .and_then(Value::as_object)
            .map(|usage| TokenUsage {
                input_tokens: count(usage.get("input_tokens")),
                output_tokens: count(usage.get("output_tokens")),
                cache_creation_tokens: count(usage.get("cache_creation_tokens")),
                cache_read_tokens: count(usage.get("cache_read_tokens")),
            });
    }
}

fn block_kind(raw: &Map<String, Value>) -> String {
    raw.get("type").filter(|value| truthy(value)).map_or_else(
        || "<missing>".into(),
        |value| {
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned)
        },
    )
}

fn read_sidecar(file: TranscriptFile<'_>, path: &Path) -> Option<Map<String, Value>> {
    let result = file.open_beside(path).and_then(|mut file| {
        let mut raw = String::new();
        file.read_to_string(&mut raw)?;
        Ok(raw)
    });
    match result {
        Ok(raw) => match serde_json::from_str(&raw) {
            Ok(Value::Object(object)) => Some(object),
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "Droid sidecar parse error");
                None
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(path = %path.display(), "Droid sidecar not present");
            None
        }
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "Droid sidecar read error");
            None
        }
    }
}

fn count(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Bool(value)) => i64::from(*value),
        Some(Value::Number(value)) => value.as_i64().unwrap_or_default(),
        Some(Value::String(value)) if !value.starts_with(['+', '-']) => {
            parse_decimal(value).unwrap_or_default()
        }
        _ => 0,
    }
}

fn sidecar_usage(object: &Map<String, Value>) -> Option<TokenUsage> {
    let usage = object.get("tokenUsage")?.as_object()?;
    Some(TokenUsage {
        input_tokens: count(usage.get("inputTokens")),
        output_tokens: count(usage.get("outputTokens"))
            .saturating_add(count(usage.get("thinkingTokens"))),
        cache_creation_tokens: count(usage.get("cacheCreationTokens")),
        cache_read_tokens: count(usage.get("cacheReadTokens")),
    })
}

#[cfg(test)]
mod tests {
    use super::strip_injected_blocks;

    #[test]
    fn injected_blocks_require_their_own_matching_close() {
        assert_eq!(
            strip_injected_blocks("α<system-reminder>one\ntwo</system-reminder>β"),
            "αβ"
        );
        assert_eq!(
            strip_injected_blocks("a<command-name>x</command-message>b"),
            "a<command-name>x</command-message>b"
        );
        assert_eq!(
            strip_injected_blocks(
                "<command-name>x</command-name>y<command-message>z</command-message>\n"
            ),
            "y"
        );
    }
}
