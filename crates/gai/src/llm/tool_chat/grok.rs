//! Dormant Grok tool-chat result and session provenance.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;

use gobby_core::ai::generation::{StopReason, ToolPolicy};

/// Evidence supplied by the exchange for one session.
pub struct GrokToolChatSessionLog {
    pub session_id: String,
    pub signals: Option<String>,
    pub updates: Vec<String>,
}

/// Data supplied by a caller-provided synthetic exchange.
pub struct GrokToolChatOutput {
    pub result: String,
    pub session_log: Option<GrokToolChatSessionLog>,
}

/// Final text and provider-reported investigation metadata.
#[derive(Debug, PartialEq, Eq)]
pub struct GrokToolChatOutcome {
    pub text: String,
    pub stop_reason: Option<StopReason>,
    pub tool_use_count: usize,
    pub tools: BTreeMap<String, usize>,
    pub turns: Option<usize>,
}

/// Resolves a supplied result and its matching session log under a read-only policy.
pub async fn run_grok_tool_chat<F, Fut>(
    _policy: ToolPolicy,
    _exchange: F,
) -> io::Result<GrokToolChatOutcome>
where
    F: FnOnce(ToolPolicy) -> Fut,
    Fut: Future<Output = io::Result<GrokToolChatOutput>>,
{
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Grok tool chat is unavailable",
    ))
}
