use std::collections::HashSet;
use std::time::Duration;

use gobby_core::agy_tools::{decode_args, tool_name};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout, timeout_at};

use super::launch::valid_value;
use super::process::Process;
use crate::hosts::state::Callbacks;
use crate::turn_output::{ToolCallEvent, ToolResultEvent, TurnEvent, TurnStreamError};
use crate::ws_turn::{TurnChunk, TurnCompletion, TurnOutput, TurnRequest, TurnUsage};

pub(super) async fn turn(
    process: &mut Process,
    request: &TurnRequest,
    output: &mut TurnOutput<'_>,
    callbacks: &Callbacks,
    idle: Duration,
) -> Result<TurnCompletion, TurnStreamError> {
    let prompt = prompt(process, request)?;
    timeout(idle, process.write_prompt(&prompt))
        .await
        .map_err(|_| TurnStreamError::Timeout)??;
    callbacks
        .prompt_delivered(&request.request_id)
        .await
        .map_err(|_| TurnStreamError::Internal)?;

    let mut deadline = Instant::now() + idle;
    let mut record = Vec::new();
    let mut state = Observations::default();
    loop {
        if Instant::now() >= deadline {
            return Err(TurnStreamError::Timeout);
        }
        timeout_at(deadline, process.read_record(&mut record))
            .await
            .map_err(|_| TurnStreamError::Timeout)??;
        let Ok(text) = std::str::from_utf8(&record) else {
            continue;
        };
        let Ok(frame) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        match frame.get("event").and_then(Value::as_str) {
            Some("result") => {
                let result = &frame["result"];
                let id = result["conversation_id"]
                    .as_str()
                    .filter(|id| valid_value(id));
                if !same_conversation(process.confirmed.as_deref(), id) {
                    return Err(TurnStreamError::Connection);
                }
                let completion = completion(
                    result,
                    id.or(process.confirmed.as_deref()),
                    state.tool_count,
                )?;
                process.confirmed = Some(completion.sdk_session_id.clone());
                return Ok(completion);
            }
            Some("init") if !state.progress && frame["init"].is_object() => {
                let id = frame["conversation_id"]
                    .as_str()
                    .filter(|id| valid_value(id));
                if id.is_some() && same_conversation(process.confirmed.as_deref(), id) {
                    state.progress = true;
                    deadline = Instant::now() + idle;
                }
            }
            Some("step_update") => {
                let step = &frame["step_update"];
                let id = step["conversation_id"]
                    .as_str()
                    .filter(|id| valid_value(id));
                if same_conversation(process.confirmed.as_deref(), id)
                    && let Some(event) = state.step(step, id)
                {
                    output
                        .event(event)
                        .await
                        .map_err(|_| TurnStreamError::OutputClosed)?;
                    state.progress = true;
                    deadline = Instant::now() + idle;
                }
            }
            _ => {}
        }
    }
}

fn prompt(process: &Process, request: &TurnRequest) -> Result<Vec<u8>, TurnStreamError> {
    let persona = process
        .persona
        .as_deref()
        .filter(|_| process.confirmed.is_none());
    let mut text = String::new();
    for prefix in [persona, request.injected_context.as_deref()]
        .into_iter()
        .flatten()
    {
        if !prefix.is_empty() {
            text.push_str(prefix);
            text.push_str("\n\n");
        }
    }
    text.push_str(&request.content);
    let mut line = serde_json::to_vec(&json!({"event": "user", "message": {"content": text}}))
        .map_err(|_| TurnStreamError::Internal)?;
    line.push(b'\n');
    Ok(line)
}

fn same_conversation(confirmed: Option<&str>, incoming: Option<&str>) -> bool {
    confirmed
        .zip(incoming)
        .is_none_or(|(expected, observed)| expected == observed)
}

#[derive(Default)]
struct Observations {
    progress: bool,
    calls: HashSet<String>,
    tool_count: u64,
}

impl Observations {
    fn step(&mut self, step: &Value, conversation: Option<&str>) -> Option<TurnEvent> {
        match step["step_type"].as_str()? {
            "agent_response" => {
                let content = step["text_delta"]
                    .as_str()
                    .filter(|text| !text.is_empty())?;
                Some(TurnEvent::Text(TurnChunk {
                    content: content.into(),
                    content_blocks: Vec::new(),
                }))
            }
            "tool" => self.tool(step, conversation?),
            _ => None,
        }
    }

    fn tool(&mut self, step: &Value, conversation: &str) -> Option<TurnEvent> {
        let id = format!("{conversation}:{}", step["step_index"].as_u64()?);
        let info = &step["tool_info"];
        match step["state"].as_str()? {
            "ACTIVE" => {
                let raw = step["tool_name"].as_str()?;
                let arguments = decode_args(&info["parameters"]);
                let (name, server) = if raw == "call_mcp_tool" {
                    let server = arguments["ServerName"]
                        .as_str()
                        .filter(|name| valid_value(name));
                    let tool = arguments["ToolName"]
                        .as_str()
                        .filter(|name| valid_value(name));
                    let Some((server, tool)) = server.zip(tool) else {
                        tracing::debug!(
                            "AGY tool observation omitted because its MCP identity is missing"
                        );
                        return None;
                    };
                    (format!("mcp__{server}__{tool}"), server.into())
                } else {
                    (tool_name(raw).into(), "agy".into())
                };
                self.calls.insert(id.clone());
                Some(TurnEvent::ToolCall(ToolCallEvent {
                    tool_call_id: id,
                    tool_name: name,
                    server_name: server,
                    arguments: arguments.as_object().cloned().unwrap_or_default(),
                    status: None,
                    tool_kind: None,
                    locations: None,
                    content_blocks: None,
                    raw_output: None,
                }))
            }
            status @ ("DONE" | "ERROR") if self.calls.remove(&id) => {
                self.tool_count = self.tool_count.saturating_add(1);
                let success = status == "DONE";
                Some(TurnEvent::ToolResult(ToolResultEvent {
                    tool_call_id: id,
                    success,
                    result: success.then(|| info.get("output").cloned()).flatten(),
                    error: (!success).then(|| "Tool failed".into()),
                    locations: None,
                    content_blocks: None,
                    raw_output: None,
                }))
            }
            _ => None,
        }
    }
}

fn completion(
    result: &Value,
    conversation: Option<&str>,
    tool_count: u64,
) -> Result<TurnCompletion, TurnStreamError> {
    if !matches!(result["status"].as_str(), Some("SUCCESS" | "CANCELED")) {
        return Err(TurnStreamError::Internal);
    }
    Ok(TurnCompletion {
        sdk_session_id: conversation.ok_or(TurnStreamError::Internal)?.into(),
        tool_calls_count: tool_count,
        usage: result
            .get("usage")
            .filter(|usage| usage.is_object())
            .map(usage),
        context_window: result["context_window"].as_u64(),
        duration_ms: result["duration_ms"].as_u64(),
    })
}

fn usage(value: &Value) -> TurnUsage {
    let input = value["input_tokens"].as_u64();
    let cache = value["cache_read_input_tokens"]
        .as_u64()
        .or_else(|| value["cache_read_tokens"].as_u64());
    let total_input = (input.is_some() || cache.is_some()).then(|| {
        input
            .unwrap_or_default()
            .saturating_add(cache.unwrap_or_default())
    });
    TurnUsage {
        cache_creation_input_tokens: value["cache_creation_input_tokens"].as_u64(),
        cache_read_input_tokens: cache,
        input_tokens: input,
        output_tokens: value["output_tokens"].as_u64(),
        total_input_tokens: total_input,
    }
}
