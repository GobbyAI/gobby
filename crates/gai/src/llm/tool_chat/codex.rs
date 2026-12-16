use std::io;
use std::sync::Arc;

use gobby_core::ai::generation::{StopReason, ToolExecutor, ToolLoopLimits};
use serde_json::Value;
use tokio::sync::mpsc;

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
pub async fn run_codex_tool_chat(
    _executor: Arc<dyn ToolExecutor>,
    _request: CodexToolChatRequest,
    _outbound: mpsc::Sender<Value>,
    _inbound: mpsc::Receiver<Value>,
) -> io::Result<CodexToolChatOutcome> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Codex tool chat is unavailable",
    ))
}
