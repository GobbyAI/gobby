use std::collections::VecDeque;
use std::path::Path;

use gobby_core::admission::py_strip;
use serde_json::{Map, Value, json};

use crate::execution_chain::chain::{
    CodexNestedExecOutcome, ExecutionChainCorrelator, explicit_result_command,
};
use crate::execution_chain::pending_execution::ExecutionState;

use super::claude_records::py_string;
use super::codex_file_changes;
use super::codex_items::{mcp_item_failure, normalize_command_execution};
use super::parser::{ParserContext, integer, message, text, truthy, unknown_content};
use super::protocol::{ParseEvent, ParsedMessage, ParsedToolEvent, TokenUsage, TranscriptRecord};

#[derive(Default)]
pub(super) struct Parser {
    searches: VecDeque<String>,
    execution: ExecutionChainCorrelator,
    cwd: Option<String>,
}

impl Parser {
    pub(super) fn snapshot_state(&self) -> Value {
        json!({
            "pending_tool_search_use_ids": self.searches,
            "execution_chain": self.execution.snapshot_state(),
            "cwd": self.cwd,
        })
    }

    pub(super) fn hydrate_state(&mut self, state: &Value) {
        self.cwd = state
            .get("cwd")
            .and_then(Value::as_str)
            .and_then(absolute_path);
        self.searches.clear();
        for search in state
            .get("pending_tool_search_use_ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            self.remember_search(search);
        }
        self.execution
            .hydrate_state(state.get("execution_chain").unwrap_or(&Value::Null));
    }

    pub(super) fn parse(
        &mut self,
        raw: &Map<String, Value>,
        context: &ParserContext,
        event: &mut ParseEvent,
    ) {
        let kind = text(raw, "type");
        if kind == Some("compacted") {
            self.execution.abandon_unresolved_calls();
            return;
        }
        let Some(payload) = raw.get("payload").and_then(Value::as_object) else {
            return;
        };
        let timestamp = context.timestamp(text(raw, "timestamp"));
        let line = RecordContext {
            index: event.parsed_index,
            timestamp: &timestamp,
            raw,
            context,
        };
        if matches!(kind, Some("session_meta" | "turn_context"))
            && let Some(cwd) = text(payload, "cwd")
        {
            self.cwd = absolute_path(cwd);
        }
        let payload_kind = text(payload, "type")
            .filter(|kind| !kind.is_empty())
            .unwrap_or("<missing>");
        let record = match kind {
            Some("turn_context") => text(payload, "model")
                .map(py_strip)
                .filter(|model| !model.is_empty())
                .map(|model| {
                    let mut record =
                        line.message("assistant", "usage", "", text(payload, "turn_id"));
                    record.model = Some(model.into());
                    TranscriptRecord::Message(record)
                }),
            Some("event_msg") => {
                let record = self.event_message(payload, payload_kind, &line, event);
                event.records.extend(record);
                event.records.extend(
                    codex_file_changes::events(raw, payload, self.cwd.as_deref())
                        .into_iter()
                        .flatten(),
                );
                return;
            }
            Some("response_item") => self
                .response_item(payload, payload_kind, &line, event)
                .map(TranscriptRecord::Message),
            _ => None,
        };
        event.records.extend(record);
    }

    fn response_item(
        &mut self,
        payload: &Map<String, Value>,
        kind: &str,
        line: &RecordContext<'_>,
        event: &mut ParseEvent,
    ) -> Option<ParsedMessage> {
        match kind {
            "message" => {
                let role = text(payload, "role").filter(|role| !role.is_empty())?;
                let role = if role == "developer" { "system" } else { role };
                Some(line.message(
                    role,
                    "text",
                    extract_text(payload.get("content")),
                    text(payload, "id"),
                ))
            }
            "function_call" | "custom_tool_call" | "web_search_call" | "tool_search_call" => {
                if let (Some(id), Some(name)) = (text(payload, "call_id"), text(payload, "name")) {
                    let input = call_arguments(payload).unwrap_or(&Value::Null);
                    self.execution.register_unattributed_call(id, name, input);
                }
                Some(self.tool_call(payload, kind, line))
            }
            "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
                if let Some(id) = text(payload, "call_id") {
                    let output = payload.get("output").unwrap_or(&Value::Null);
                    event.codex_exec_outcomes = self.resolve(id, output, line.timestamp);
                }
                Some(self.tool_output(payload, kind, line))
            }
            "reasoning" => None,
            _ => {
                let kind = format!("response_item/{kind}");
                let mut record = line.message(
                    "assistant",
                    &kind,
                    unknown_content(&kind, payload),
                    text(payload, "id"),
                );
                record.raw_json = payload.clone();
                Some(record)
            }
        }
    }

    fn event_message(
        &mut self,
        payload: &Map<String, Value>,
        kind: &str,
        line: &RecordContext<'_>,
        event: &mut ParseEvent,
    ) -> Option<TranscriptRecord> {
        match kind {
            "mcp_tool_call_begin" | "mcp_tool_call_end" => {
                mcp_invocation(payload, kind == "mcp_tool_call_end", line)
                    .map(TranscriptRecord::ToolEvent)
            }
            "token_count" => Some(TranscriptRecord::Message(token_record(payload, line))),
            "item_completed" => {
                let item = payload.get("item")?.as_object()?;
                match text(item, "type") {
                    Some("CommandExecution") => {
                        let normalized = normalize_command_execution(payload.get("item")?)?;
                        let code = normalized.exit_code?;
                        let id = text(item, "id").unwrap_or("command-execution");
                        event.codex_exec_outcomes.push(CodexNestedExecOutcome {
                            identity: format!("{id}:0"),
                            timestamp: line.timestamp.into(),
                            command: normalized.command,
                            result: Map::from_iter([
                                ("exit_code".into(), code.into()),
                                ("success".into(), normalized.success.into()),
                                ("output".into(), normalized.output.into()),
                                (
                                    "outcome_provenance".into(),
                                    "codex.event_msg.command_execution".into(),
                                ),
                            ]),
                        });
                    }
                    Some("McpToolCall") => {
                        event.codex_mcp_calls.push(ParsedToolEvent {
                            phase: "end".into(),
                            call_id: text(item, "id").map(str::to_owned),
                            server: text(item, "server").map(str::to_owned),
                            tool: text(item, "tool").map(str::to_owned),
                            arguments: item
                                .get("arguments")
                                .and_then(Value::as_object)
                                .cloned()
                                .unwrap_or_default(),
                            timestamp: line.timestamp.into(),
                            raw_json: line.raw.clone(),
                            result: item
                                .get("result")
                                .filter(|result| !result.is_null())
                                .cloned(),
                            error: mcp_item_failure(item),
                            ..ParsedToolEvent::default()
                        });
                    }
                    _ => {}
                }
                None
            }
            _ => None,
        }
    }

    fn resolve(
        &mut self,
        call_id: &str,
        output: &Value,
        timestamp: &str,
    ) -> Vec<CodexNestedExecOutcome> {
        let resolution = self.execution.resolve_output(call_id, output);
        let Some(pending) = resolution.execution else {
            return Vec::new();
        };
        let results = match resolution.state {
            ExecutionState::Pending | ExecutionState::Unrelated => return Vec::new(),
            ExecutionState::Terminal => resolution.results,
            ExecutionState::Unknown => vec![Map::from_iter([
                ("success".into(), Value::Null),
                ("outcome_provenance".into(), "codex.execution_chain".into()),
                ("unknown_reason".into(), resolution.reason.into()),
            ])],
        };
        let one = results.len() == 1;
        results
            .into_iter()
            .enumerate()
            .filter_map(|(index, result)| {
                let command = explicit_result_command(&result)
                    .or_else(|| one.then_some(pending.literal_command.as_deref()).flatten())?;
                Some(CodexNestedExecOutcome {
                    identity: format!("{}:{index}", pending.outer_call_id),
                    timestamp: timestamp.into(),
                    command: command.into(),
                    result,
                })
            })
            .collect()
    }

    fn remember_search(&mut self, id: &str) {
        if !self.searches.iter().any(|previous| previous == id) {
            self.searches.push_back(id.into());
        }
    }

    fn tool_call(
        &mut self,
        payload: &Map<String, Value>,
        kind: &str,
        line: &RecordContext<'_>,
    ) -> ParsedMessage {
        let mut id = text(payload, "call_id").map(str::to_owned);
        let (name, input) = match kind {
            "tool_search_call" => {
                let search =
                    search_id(payload).unwrap_or_else(|| format!("tool-search-{}", line.index));
                self.remember_search(&search);
                id = Some(search);
                let arguments = ["arguments", "input", "content"]
                    .into_iter()
                    .map(|key| tool_payload(payload.get(key)))
                    .find(|arguments| !arguments.is_empty())
                    .unwrap_or_else(|| {
                        ["query", "limit"]
                            .into_iter()
                            .filter_map(|key| Some((key.into(), payload.get(key)?.clone())))
                            .collect()
                    });
                ("tool_search".into(), arguments)
            }
            "web_search_call" => {
                let mut action = payload
                    .get("action")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if let Some(status) = payload.get("status").filter(|status| !status.is_null()) {
                    action.insert("status".into(), status.clone());
                }
                ("WebSearch".into(), action)
            }
            _ => {
                let name = payload
                    .get("name")
                    .filter(|name| truthy(name))
                    .map_or_else(|| "unknown".into(), py_string);
                let mut arguments = tool_payload(call_arguments(payload));
                if kind == "custom_tool_call"
                    && let Some(status) = payload.get("status").filter(|status| !status.is_null())
                {
                    arguments.entry("status").or_insert_with(|| status.clone());
                }
                (name, arguments)
            }
        };
        let name = if matches!(name.as_str(), "exec" | "wait") {
            format!("functions.{name}")
        } else {
            name
        };
        let input = match &self.cwd {
            Some(cwd) => {
                let mut merged = Map::from_iter([("cwd".into(), Value::from(cwd.as_str()))]);
                merged.extend(input);
                merged
            }
            None => input,
        };
        let raw_id = text(payload, "id")
            .filter(|id| !id.is_empty())
            .or(id.as_deref());
        let mut record = line.message(
            "assistant",
            "tool_use",
            format!("Tool call: {name}"),
            raw_id,
        );
        record.tool_name = Some(name);
        record.tool_input = Some(input);
        record.tool_use_id = id;
        record
    }

    fn tool_output(
        &mut self,
        payload: &Map<String, Value>,
        kind: &str,
        line: &RecordContext<'_>,
    ) -> ParsedMessage {
        let mut id = text(payload, "call_id").map(str::to_owned);
        let output = if kind == "tool_search_output" {
            id = Some(match search_id(payload) {
                Some(id) => {
                    self.searches.retain(|pending| pending != &id);
                    id
                }
                None => self
                    .searches
                    .pop_front()
                    .unwrap_or_else(|| format!("tool-search-{}", line.index)),
            });
            payload.get("output").cloned().unwrap_or_else(|| {
                let selected: Map<_, _> = ["tools", "tools_count", "status", "execution"]
                    .into_iter()
                    .filter_map(|key| Some((key.into(), payload.get(key)?.clone())))
                    .collect();
                Value::Object(if selected.is_empty() {
                    payload
                        .iter()
                        .filter(|(key, _)| !matches!(key.as_str(), "type" | "id" | "call_id"))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect()
                } else {
                    selected
                })
            })
        } else {
            payload.get("output").cloned().unwrap_or_else(|| "".into())
        };
        let (content, result) = normalize_output(output);
        let raw_id = text(payload, "id")
            .filter(|id| !id.is_empty())
            .or(id.as_deref());
        let mut record = line.message("tool", "tool_result", content, raw_id);
        record.tool_name = (kind == "tool_search_output").then(|| "tool_search".into());
        record.tool_result = Some(result);
        record.tool_use_id = id;
        record
    }
}

struct RecordContext<'a> {
    index: usize,
    timestamp: &'a str,
    raw: &'a Map<String, Value>,
    context: &'a ParserContext,
}

impl RecordContext<'_> {
    fn message(
        &self,
        role: &str,
        kind: &str,
        content: impl Into<Value>,
        raw_id: Option<&str>,
    ) -> ParsedMessage {
        let mut record = message(self.index, role, kind, content, self.timestamp, self.raw);
        record.message_id = raw_id
            .map(py_strip)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| self.context.message_id("codex", self.index))
            .or_else(|| Some(format!("codex:codex:{}", self.index)));
        record
    }
}

fn absolute_path(path: &str) -> Option<String> {
    Path::new(path).is_absolute().then(|| path.into())
}

fn call_arguments(payload: &Map<String, Value>) -> Option<&Value> {
    payload
        .get("input")
        .filter(|value| !value.is_null())
        .or_else(|| payload.get("arguments"))
}

fn search_id(payload: &Map<String, Value>) -> Option<String> {
    ["call_id", "id"]
        .into_iter()
        .filter_map(|key| payload.get(key).filter(|value| !value.is_null()))
        .map(py_string)
        .find(|id| !id.is_empty())
}

fn tool_payload(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(object)) => object.clone(),
        Some(Value::String(input)) => match serde_json::from_str(input) {
            Ok(Value::Object(object)) => object,
            Ok(value) => Map::from_iter([("value".into(), value)]),
            Err(_) => Map::from_iter([("raw".into(), input.as_str().into())]),
        },
        _ => Map::new(),
    }
}

fn normalize_output(output: Value) -> (String, Map<String, Value>) {
    match output {
        Value::String(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(object)) => {
                let content = text(&object, "output")
                    .map(str::to_owned)
                    .unwrap_or_else(|| py_string(&Value::Object(object.clone())));
                (content, object)
            }
            Ok(value) => (py_string(&value), Map::from_iter([("value".into(), value)])),
            Err(_) => (raw.clone(), Map::from_iter([("output".into(), raw.into())])),
        },
        Value::Object(object) => (py_string(&Value::Object(object.clone())), object),
        value => (
            py_string(&value),
            Map::from_iter([("output".into(), value)]),
        ),
    }
}

pub(super) fn extract_text(blocks: Option<&Value>) -> String {
    match blocks {
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(Value::as_object)
            .filter(|block| matches!(text(block, "type"), Some("input_text" | "output_text")))
            .filter_map(|block| text(block, "text"))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        Some(value) if truthy(value) => py_string(value),
        _ => String::new(),
    }
}

fn count(usage: &Map<String, Value>, names: &[&str]) -> i64 {
    names
        .iter()
        .find_map(|key| usage.get(*key).filter(|value| truthy(value)))
        .and_then(integer)
        .unwrap_or_default()
}

fn token_record(payload: &Map<String, Value>, line: &RecordContext<'_>) -> ParsedMessage {
    let info = payload.get("info").and_then(Value::as_object);
    let recent = info.and_then(|info| info.get("last_token_usage"));
    let total = info
        .and_then(|info| info.get("total_token_usage"))
        .and_then(Value::as_object);
    let usage = recent
        .filter(|usage| truthy(usage))
        .or_else(|| info?.get("total_token_usage"))
        .and_then(Value::as_object)
        .unwrap_or(payload);
    let input = |usage| count(usage, &["input_tokens", "inputTokens"]);
    let output = |usage| count(usage, &["output_tokens", "outputTokens"]);
    let cached = |usage| count(usage, &["cached_input_tokens", "cachedInputTokens"]);
    let tokens = TokenUsage {
        input_tokens: input(usage).saturating_sub(cached(usage)).max(0),
        output_tokens: output(usage),
        cache_creation_tokens: count(
            usage,
            &["cache_creation_input_tokens", "cacheCreationInputTokens"],
        ),
        cache_read_tokens: cached(usage),
    };
    let id = ["message_id", "id"]
        .into_iter()
        .find_map(|key| text(payload, key).filter(|id| !id.is_empty()))
        .map(str::to_owned)
        .or_else(|| {
            let total = total?;
            let session = line
                .context
                .session_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .unwrap_or("codex");
            Some(format!(
                "{session}:codex:{}:{}:{}:{}",
                count(total, &["total_tokens"]),
                input(total),
                cached(total),
                output(total)
            ))
        });
    let mut record = line.message("assistant", "usage", "", id.as_deref());
    record.usage = Some(tokens);
    record.model = usage
        .get("model")
        .filter(|model| truthy(model))
        .or_else(|| {
            ["model", "model_id", "modelId"]
                .into_iter()
                .find_map(|key| payload.get(key).filter(|model| truthy(model)))
        })
        .map(py_string);
    if tokens == TokenUsage::default() {
        record.context_used_tokens = recent
            .and_then(|usage| integer(usage.get("total_tokens")?))
            .filter(|tokens| *tokens > 0);
    }
    record
}

fn mcp_invocation(
    payload: &Map<String, Value>,
    end: bool,
    line: &RecordContext<'_>,
) -> Option<ParsedToolEvent> {
    let invocation = payload.get("invocation")?.as_object()?;
    let arguments = match invocation.get("arguments") {
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(Value::String(arguments)) => match serde_json::from_str::<Value>(arguments) {
            Ok(Value::Object(arguments)) => arguments,
            Err(_) => Map::from_iter([("raw".into(), arguments.as_str().into())]),
            _ => Map::new(),
        },
        _ => Map::new(),
    };
    let duration_ns = payload.get("duration").and_then(|duration| {
        let secs = duration.get("secs")?.as_i64()?;
        let nanos = duration.get("nanos")?.as_i64()?;
        secs.checked_mul(1_000_000_000)?.checked_add(nanos)
    });
    let (result, error) = match end.then(|| payload.get("result")?.as_object()).flatten() {
        Some(result) if result.contains_key("Ok") => (
            result.get("Ok").filter(|value| !value.is_null()).cloned(),
            None,
        ),
        Some(result) if result.contains_key("Err") => (
            None,
            result.get("Err").filter(|value| !value.is_null()).cloned(),
        ),
        Some(result) => (Some(Value::Object(result.clone())), None),
        None => (None, None),
    };
    Some(ParsedToolEvent {
        phase: if end { "end".into() } else { "begin".into() },
        call_id: text(payload, "call_id").map(str::to_owned),
        server: text(invocation, "server").map(str::to_owned),
        tool: text(invocation, "tool").map(str::to_owned),
        arguments,
        timestamp: line.timestamp.into(),
        raw_json: line.raw.clone(),
        result,
        error,
        duration_ns,
    })
}
