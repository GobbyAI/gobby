use std::collections::VecDeque;
use std::io;
use std::sync::Arc;

use gobby_core::ai::generation::{StopReason, ToolCall, ToolExecutor, ToolLoopLimits, ToolSchema};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::mcp_server::tool_result_is_error;

const MAX_EARLY_TURN_EVENTS: usize = 64;

/// Caller-resolved input for one Codex tool-chat turn.
pub struct CodexToolChatRequest {
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub project_path: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub limits: ToolLoopLimits,
}

/// Text and tool investigations observed during the exchange.
#[derive(Debug)]
pub struct CodexToolChatOutcome {
    pub text: String,
    pub turns: usize,
    pub calls_used: usize,
    pub stop_reason: StopReason,
}

/// Runs one turn on a caller-supplied, initialized JSON-RPC exchange.
/// The exchange is exclusive to this run. The executor bounds tool work and
/// result size, and the exchange owner supplies the overall deadline.
pub async fn run_codex_tool_chat(
    executor: Arc<dyn ToolExecutor>,
    request: CodexToolChatRequest,
    outbound: mpsc::Sender<Value>,
    inbound: mpsc::Receiver<Value>,
) -> io::Result<CodexToolChatOutcome> {
    let mut exchange = Exchange {
        outbound,
        inbound,
        early_turn_events: VecDeque::new(),
    };
    let schemas = executor.schemas();
    let thread = exchange
        .start(1, "thread/start", thread_params(&request, &schemas))
        .await?;
    let thread_id = nonempty_id(&thread["thread"]["id"])?;
    let turn = exchange
        .start(2, "turn/start", turn_params(&request, thread_id))
        .await?;
    let turn_id = nonempty_id(&turn["turn"]["id"])?;
    let mut outcome = CodexToolChatOutcome {
        text: String::new(),
        turns: 0,
        calls_used: 0,
        stop_reason: StopReason::Completed,
    };

    loop {
        let frame = exchange.next_turn_frame().await?;
        let params = &frame["params"];
        let method = frame["method"].as_str();
        if let (Some(method), Some(id)) = (method, frame.get("id")) {
            if method != "item/tool/call" {
                exchange.reject(id, -32601, "Method not found").await?;
                continue;
            }
            if params["threadId"] != thread_id || params["turnId"] != turn_id {
                exchange
                    .reject(id, -32602, "Tool call is outside the active turn")
                    .await?;
                continue;
            }
            let stop = if turn_limit_reached(request.limits, &outcome) {
                Some(StopReason::MaxTurns)
            } else if outcome.calls_used >= request.limits.max_tool_calls {
                Some(StopReason::MaxToolCalls)
            } else {
                None
            };
            let text = if let Some(reason) = stop {
                exchange
                    .interrupt(&mut outcome, reason, thread_id, turn_id)
                    .await?;
                format!(
                    "[error: {} exhausted before tool execution]",
                    reason.as_str()
                )
            } else if let Some(name) = params["tool"].as_str() {
                outcome.calls_used += 1;
                run_tool(&executor, &schemas, id, name, params).await
            } else {
                "[error: dynamic tool request omitted tool name]".into()
            };
            exchange
                .send(json!({"jsonrpc":"2.0", "id":id, "result":{
                    "contentItems":[{"type":"inputText", "text":text}],
                    "success":!tool_result_is_error(&text),
                }}))
                .await?;
            continue;
        }
        let notification_thread = params["threadId"]
            .as_str()
            .or(params["turn"]["threadId"].as_str());
        let notification_turn = params["turnId"].as_str().or(params["turn"]["id"].as_str());
        if notification_thread.is_some_and(|id| id != thread_id)
            || notification_turn.is_some_and(|id| id != turn_id)
        {
            continue;
        }
        match method {
            Some("rawResponse/completed") => {
                outcome.turns += 1;
                if turn_limit_reached(request.limits, &outcome) {
                    exchange
                        .interrupt(&mut outcome, StopReason::MaxTurns, thread_id, turn_id)
                        .await?;
                }
            }
            Some("item/completed") => {
                let text = final_text(params);
                if !text.is_empty() {
                    outcome.text = text;
                }
            }
            Some("turn/completed") => {
                let status = params["turn"]["status"]
                    .as_str()
                    .or(params["status"].as_str());
                if !params["turn"]["error"].is_null()
                    || !params["error"].is_null()
                    || status.is_some_and(|status| {
                        status.eq_ignore_ascii_case("failed")
                            || status.eq_ignore_ascii_case("error")
                    })
                {
                    return Err(io::Error::other("Codex turn failed"));
                }
                break;
            }
            Some("turn/failed" | "thread/closed") => {
                return Err(io::Error::other(
                    "Codex exchange ended before turn completion",
                ));
            }
            _ if frame["id"] == 3 && frame.get("error").is_some() => {
                return Err(io::Error::other("Codex rejected the turn interrupt"));
            }
            _ => {}
        }
    }

    if outcome.turns == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Codex exchange omitted rawResponse/completed",
        ));
    }
    if !outcome.stop_reason.is_completed() {
        outcome.text.clear();
    } else if outcome.text.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Codex exchange omitted the final message",
        ));
    }
    Ok(outcome)
}

fn thread_params(request: &CodexToolChatRequest, schemas: &[ToolSchema]) -> Value {
    let dynamic_tools: Vec<_> = schemas
        .iter()
        .map(|schema| {
            json!({
                "type": "function", "name": schema.name, "description": schema.description,
                "inputSchema": schema.parameters,
            })
        })
        .collect();
    let mut params = json!({
        "approvalPolicy": "never", "sandbox": "read-only", "ephemeral": true,
        "experimentalRawEvents": true, "dynamicTools": dynamic_tools,
    });
    if let Some(cwd) = request
        .project_path
        .as_deref()
        .filter(|cwd| !cwd.is_empty())
    {
        params["cwd"] = json!(cwd);
    }
    if let Some(model) = request.model.as_deref().filter(|model| !model.is_empty()) {
        params["model"] = json!(model);
    }
    params
}

fn turn_params(request: &CodexToolChatRequest, thread_id: &str) -> Value {
    let mut input = Vec::with_capacity(2);
    if let Some(context) = request
        .system_prompt
        .as_deref()
        .filter(|context| !context.is_empty())
    {
        input.push(json!({"type":"text", "text":context}));
    }
    input.push(json!({"type":"text", "text":request.prompt}));
    let mut params = json!({"threadId": thread_id, "input": input});
    if let Some(effort) = request
        .reasoning_effort
        .as_deref()
        .filter(|effort| !effort.is_empty() && *effort != "auto")
    {
        params["effort"] = json!(effort);
    }
    params
}

fn final_text(params: &Value) -> String {
    if let Some(delta) = params["delta"].as_str().filter(|delta| !delta.is_empty()) {
        return delta.into();
    }
    let item = &params["item"];
    if let Some(text) = item["text"].as_str()
        && item["type"] == "agentMessage"
    {
        return text.into();
    }
    let content = &item["content"];
    if let Some(text) = content.as_str() {
        return text.into();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| {
            block["text"]
                .as_str()
                .filter(|text| !text.is_empty())
                .or(block["delta"].as_str())
        })
        .collect()
}

fn turn_limit_reached(limits: ToolLoopLimits, outcome: &CodexToolChatOutcome) -> bool {
    limits.max_turns.is_some_and(|limit| outcome.turns >= limit)
}

async fn run_tool(
    executor: &Arc<dyn ToolExecutor>,
    schemas: &[ToolSchema],
    id: &Value,
    name: &str,
    params: &Value,
) -> String {
    if !schemas.iter().any(|schema| schema.name == name) {
        return "[error: tool is not exposed by this runtime]".into();
    }
    if !params["arguments"].is_object() {
        return "[error: dynamic tool arguments must be an object]".into();
    }
    let call = ToolCall {
        id: id.as_str().map_or_else(|| id.to_string(), str::to_owned),
        name: name.into(),
        arguments: params["arguments"].clone(),
    };
    let executor = Arc::clone(executor);
    match tokio::task::spawn_blocking(move || executor.execute(&call)).await {
        Ok(Ok(text)) => text,
        Ok(Err(error)) => format!("[error: {error}]"),
        Err(_) => "[error: tool worker failed]".into(),
    }
}

fn nonempty_id(value: &Value) -> io::Result<&str> {
    value.as_str().filter(|id| !id.is_empty()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Codex response omitted the thread or turn ID",
        )
    })
}

struct Exchange {
    outbound: mpsc::Sender<Value>,
    inbound: mpsc::Receiver<Value>,
    early_turn_events: VecDeque<Value>,
}

impl Exchange {
    async fn next_turn_frame(&mut self) -> io::Result<Value> {
        if let Some(frame) = self.early_turn_events.pop_front() {
            return Ok(frame);
        }
        self.receive().await
    }

    async fn send(&self, frame: Value) -> io::Result<()> {
        self.outbound.send(frame).await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Codex exchange closed while sending",
            )
        })
    }

    async fn receive(&mut self) -> io::Result<Value> {
        let frame = self.inbound.recv().await.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Codex exchange closed while receiving",
            )
        })?;
        if frame["jsonrpc"] != "2.0"
            || frame
                .get("method")
                .is_some_and(|method| !method.is_string())
            || frame
                .get("id")
                .is_some_and(|id| !id.is_string() && !id.is_i64() && !id.is_u64())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid Codex JSON-RPC envelope",
            ));
        }
        Ok(frame)
    }

    async fn reject(&self, id: &Value, code: i32, message: &str) -> io::Result<()> {
        self.send(json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}}))
            .await
    }

    async fn start(&mut self, id: u64, method: &str, params: Value) -> io::Result<Value> {
        self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .await?;
        loop {
            let mut frame = self.receive().await?;
            if let Some(notification) = frame["method"].as_str() {
                if let Some(id) = frame.get("id") {
                    self.reject(id, -32600, "No active Codex turn").await?;
                } else if method == "turn/start"
                    && matches!(
                        notification,
                        "rawResponse/completed"
                            | "item/completed"
                            | "turn/completed"
                            | "turn/failed"
                            | "thread/closed"
                    )
                {
                    // The peer may emit turn notifications before acknowledging turn/start.
                    // Replay them in wire order once the reply identifies the active turn.
                    if self.early_turn_events.len() == MAX_EARLY_TURN_EVENTS {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Too many Codex notifications before the turn reply",
                        ));
                    }
                    self.early_turn_events.push_back(frame);
                }
            } else if frame["id"] == id {
                if frame.get("error").is_some() {
                    return Err(io::Error::other(format!("Codex rejected {method}")));
                }
                return Ok(frame["result"].take());
            }
        }
    }

    async fn interrupt(
        &self,
        outcome: &mut CodexToolChatOutcome,
        reason: StopReason,
        thread_id: &str,
        turn_id: &str,
    ) -> io::Result<()> {
        if outcome.stop_reason.is_completed() {
            outcome.stop_reason = reason;
            self.send(
                json!({"jsonrpc":"2.0", "id":3, "method":"turn/interrupt", "params":{
                    "threadId":thread_id, "turnId":turn_id,
                }}),
            )
            .await?;
        }
        Ok(())
    }
}
