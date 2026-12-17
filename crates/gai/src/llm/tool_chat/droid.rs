use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use gobby_core::ai::generation::{StopReason, ToolExecutor, ToolLoopLimits};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::mcp_server::ToolRuntimeMcpServer;

pub(super) const FACTORY_API_VERSION: &str = "1.0.0";
pub(super) const FACTORY_PROTOCOL_VERSION: &str = "1.131.0";
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Caller-resolved input for one Droid tool-chat exchange.
pub struct DroidToolChatRequest {
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub limits: ToolLoopLimits,
}

/// Run-local MCP connection made available to the isolated exchange.
pub struct DroidToolChatSession {
    pub address: SocketAddr,
    authorization: String,
}

impl DroidToolChatSession {
    /// Returns the run-local MCP Authorization header value.
    pub fn authorization_header(&self) -> &str {
        &self.authorization
    }
}

/// The caller owns framing and supplies one complete JSON line per message.
pub struct DroidToolChatStream {
    pub outbound: mpsc::Sender<String>,
    pub inbound: mpsc::Receiver<String>,
}

/// Final text, observed assistant turns, and MCP tool calls for this run.
#[derive(Debug)]
pub struct DroidToolChatOutcome {
    pub text: String,
    pub turns: usize,
    pub calls_used: usize,
    pub stop_reason: StopReason,
}

/// Runs an ordinary stream exchange using the run-local loopback MCP server.
/// The caller supplies an exclusive, initialized exchange, bounds frame reads
/// and tool execution, and owns the overall deadline.
pub async fn run_droid_tool_chat<F>(
    executor: Arc<dyn ToolExecutor>,
    request: DroidToolChatRequest,
    exchange: F,
) -> io::Result<DroidToolChatOutcome>
where
    F: FnOnce(DroidToolChatSession) -> DroidToolChatStream,
{
    let server = ToolRuntimeMcpServer::start(executor, request.limits).await?;
    let stream = exchange(DroidToolChatSession {
        address: server.address(),
        authorization: server.authorization_header().into(),
    });
    run_initialized_stream(server, request, stream).await
}

pub(super) async fn run_initialized_stream(
    server: ToolRuntimeMcpServer,
    request: DroidToolChatRequest,
    stream: DroidToolChatStream,
) -> io::Result<DroidToolChatOutcome> {
    let outcome = run_stream(&server, request, stream).await;
    let calls_used = server.stop_and_count().await;
    let mut outcome = outcome?;
    outcome.calls_used = calls_used?;
    Ok(outcome)
}

async fn run_stream(
    server: &ToolRuntimeMcpServer,
    request: DroidToolChatRequest,
    mut stream: DroidToolChatStream,
) -> io::Result<DroidToolChatOutcome> {
    let prompt = match request.system_prompt.filter(|text| !text.is_empty()) {
        Some(context) => format!("{context}\n\n{}", request.prompt),
        None => request.prompt,
    };
    stream
        .request("1", "droid.add_user_message", json!({"text":prompt}))
        .await?;
    let mut outcome = DroidToolChatOutcome {
        text: String::new(),
        turns: 0,
        calls_used: 0,
        stop_reason: StopReason::Completed,
    };
    let mut acknowledged = false;
    let mut interrupt_pending = false;
    let mut saw_work = false;
    let mut idle = false;

    while !acknowledged || !idle || interrupt_pending {
        let frame = tokio::select! {
            biased;
            reason = server.wait_for_budget_refusal(), if outcome.stop_reason.is_completed() => {
                outcome.stop_reason = reason;
                interrupt_pending = true;
                stream.request("2", "droid.interrupt_session", json!({})).await?;
                continue;
            }
            frame = stream.receive() => frame?,
        };
        match frame["type"].as_str() {
            Some("response") if frame["id"] == "1" && !acknowledged => {
                if !frame["error"].is_null() || frame.get("result").is_none() {
                    return Err(io::Error::other("Droid rejected the user message"));
                }
                acknowledged = true;
            }
            Some("response") if frame["id"] == "2" && interrupt_pending => {
                if !frame["error"].is_null() || frame.get("result").is_none() {
                    return Err(io::Error::other("Droid rejected the interrupt"));
                }
                interrupt_pending = false;
            }
            Some("request") => {
                let id = frame["id"]
                    .as_str()
                    .ok_or_else(|| invalid("Droid request omitted a string ID"))?;
                let method = frame["method"]
                    .as_str()
                    .ok_or_else(|| invalid("Droid request omitted a method"))?;
                if matches!(method, "droid.request_permission" | "droid.ask_user") {
                    let message = "Native Droid interactions are disabled for tool_chat";
                    stream.reject(id, -32000, message).await?;
                    return Err(invalid(message));
                }
                stream.reject(id, -32601, "Method not found").await?;
            }
            _ if !idle
                && frame["method"] == "droid.session_notification"
                && frame.get("id").is_none() =>
            {
                let notification = &frame["params"]["notification"];
                match notification["type"].as_str() {
                    Some("create_message") if notification["message"]["role"] == "assistant" => {
                        server.record_turn();
                        outcome.turns += 1;
                        let candidate = assistant_text(&notification["message"]);
                        if !candidate.is_empty() {
                            outcome.text = candidate;
                        }
                    }
                    Some("droid_working_state_changed") => {
                        if let Some(state) = notification["newState"].as_str() {
                            if state == "idle" {
                                idle = saw_work;
                            } else {
                                saw_work = true;
                            }
                        }
                    }
                    Some("error") => {
                        return Err(io::Error::other("Droid reported a session error"));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if !outcome.stop_reason.is_completed() {
        outcome.text.clear();
    } else if outcome.text.is_empty() {
        return Err(invalid("Droid exchange omitted an assistant answer"));
    }
    Ok(outcome)
}

fn assistant_text(message: &Value) -> String {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn protocol_supported(version: &Value) -> bool {
    let Some(version) = version.as_str() else {
        return false;
    };
    let mut parts = version.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if ![major, minor, patch]
        .iter()
        .all(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }
    matches!((major.parse::<u32>(), minor.parse::<u32>(), patch.parse::<u32>()),
        (Ok(1), Ok(minor), Ok(_)) if minor >= 131)
}

impl DroidToolChatStream {
    async fn request(&self, id: &str, method: &str, params: Value) -> io::Result<()> {
        self.send(json!({
            "jsonrpc":"2.0", "factoryApiVersion":FACTORY_API_VERSION, "factoryProtocolVersion":FACTORY_PROTOCOL_VERSION,
            "type":"request", "id":id, "method":method, "params":params,
        })).await
    }

    async fn reject(&self, id: &str, code: i32, message: &str) -> io::Result<()> {
        self.send(json!({
            "jsonrpc":"2.0", "factoryApiVersion":FACTORY_API_VERSION, "factoryProtocolVersion":FACTORY_PROTOCOL_VERSION,
            "type":"response", "id":id, "error":{"code":code, "message":message},
        })).await
    }

    async fn send(&self, value: Value) -> io::Result<()> {
        let line = format!("{value}\n");
        if line.len() > MAX_LINE_BYTES {
            return Err(invalid("Outgoing Droid line exceeds its byte limit"));
        }
        self.outbound.send(line).await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Droid exchange closed while sending",
            )
        })
    }

    async fn receive(&mut self) -> io::Result<Value> {
        let line = self.inbound.recv().await.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Droid exchange closed before completion",
            )
        })?;
        if line.len() > MAX_LINE_BYTES || !line.ends_with('\n') {
            return Err(invalid("Droid exchange did not supply a bounded JSON line"));
        }
        let frame: Value =
            serde_json::from_str(&line).map_err(|_| invalid("Droid emitted invalid JSON"))?;
        if frame["jsonrpc"] != "2.0"
            || frame
                .get("method")
                .is_some_and(|method| !method.is_string())
            || frame.get("id").is_some_and(|id| !id.is_string())
            || (frame["type"] == "response" && frame.get("method").is_some())
        {
            return Err(invalid("Invalid Droid JSON-RPC envelope"));
        }
        if !protocol_supported(&frame["factoryProtocolVersion"]) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unsupported Droid protocol version",
            ));
        }
        Ok(frame)
    }
}
