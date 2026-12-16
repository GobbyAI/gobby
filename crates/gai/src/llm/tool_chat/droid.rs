use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use gobby_core::ai::generation::{StopReason, ToolExecutor, ToolLoopLimits};
use tokio::sync::mpsc;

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
pub async fn run_droid_tool_chat<F>(
    _executor: Arc<dyn ToolExecutor>,
    _request: DroidToolChatRequest,
    _exchange: F,
) -> io::Result<DroidToolChatOutcome>
where
    F: FnOnce(DroidToolChatSession) -> DroidToolChatStream,
{
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Droid tool chat is unavailable",
    ))
}
