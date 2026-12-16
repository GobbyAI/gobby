//! Server-owned tool loops for OpenAI-compatible endpoints.

use std::future::Future;
use std::sync::Arc;

use gobby_core::ai::generation::{ChatMessage, ToolExecutor, ToolLoopLimits, ToolLoopOutcome};
use gobby_core::ai_types::AiError;
use serde_json::Value;

/// Runs the tool loop over a caller-owned endpoint exchange.
pub async fn run_endpoint_tool_loop<F, Fut>(
    _send: F,
    _model: String,
    _executor: Arc<dyn ToolExecutor>,
    _messages: Vec<ChatMessage>,
    _limits: ToolLoopLimits,
    _max_tokens: Option<usize>,
) -> Result<ToolLoopOutcome, AiError>
where
    F: Fn(Value) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Value, AiError>> + Send,
{
    Err(AiError::NotConfigured {
        capability: Some("tool_chat".into()),
        message: "endpoint tool loop unavailable".into(),
    })
}
