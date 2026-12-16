//! Dormant Claude-style turn and investigation mapping.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use gobby_core::ai::generation::{StopReason, ToolExecutor, ToolLoopLimits};
use gobby_core::ai_types::TokenUsage;
use serde_json::Value;

/// Caller-resolved input for one synthetic or provider-owned exchange.
pub struct ClaudeToolChatRequest {
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub limits: ToolLoopLimits,
}

/// Run-local MCP connection and the exact names offered to the exchange.
pub struct ClaudeToolChatSession {
    pub request: ClaudeToolChatRequest,
    pub server_name: &'static str,
    pub address: SocketAddr,
    pub allowed_tools: Vec<String>,
    authorization: String,
}

impl ClaudeToolChatSession {
    /// Returns the authorization header for this loopback connection.
    pub fn authorization_header(&self) -> &str {
        &self.authorization
    }
}

/// Provider-reported completion and investigation fields.
#[derive(Debug, Default)]
pub struct ClaudeToolChatAnswer {
    pub text: String,
    pub model: Option<String>,
    pub tool_use_count: usize,
    pub turns: Option<usize>,
    pub tools: BTreeMap<String, usize>,
    pub usage: Option<TokenUsage>,
    pub applied_reasoning_effort: Option<String>,
}

/// Terminal event from the caller-owned exchange.
pub enum ClaudeToolChatCompletion {
    Answer(ClaudeToolChatAnswer),
    MaxTurns,
}

/// An observed call executed by the loopback tool runtime.
#[derive(Debug, PartialEq)]
pub struct ClaudeToolInvocation {
    pub tool_name: String,
    pub arguments: Value,
    pub result_size_bytes: usize,
    pub ok: bool,
}

/// Final answer and independently observed tool investigation.
#[derive(Debug)]
pub struct ClaudeToolChatOutcome {
    pub answer: ClaudeToolChatAnswer,
    pub stop_reason: StopReason,
    pub calls_used: usize,
    pub budget_exhausted: bool,
    pub trace_available: bool,
    pub trace: Vec<ClaudeToolInvocation>,
}

/// Runs an injected exchange over the dormant loopback MCP protocol.
pub async fn run_claude_tool_chat<F, Fut>(
    _executor: Arc<dyn ToolExecutor>,
    _request: ClaudeToolChatRequest,
    _exchange: F,
) -> io::Result<ClaudeToolChatOutcome>
where
    F: FnOnce(ClaudeToolChatSession) -> Fut,
    Fut: Future<Output = io::Result<ClaudeToolChatCompletion>>,
{
    Err(io::ErrorKind::Unsupported.into())
}
