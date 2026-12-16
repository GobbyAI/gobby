//! Dormant Claude-style turn and investigation mapping.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::ai::generation::{
    StopReason, ToolCall, ToolError, ToolExecutor, ToolLoopLimits, ToolSchema,
};
use gobby_core::ai_types::TokenUsage;
use serde_json::Value;

use super::mcp_server::{ToolRuntimeMcpServer, tool_result_is_error};

const REPO_SERVER_NAME: &str = "repo";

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
/// The supplied executor must bound each call. Teardown waits for active work.
pub async fn run_claude_tool_chat<F, Fut>(
    executor: Arc<dyn ToolExecutor>,
    mut request: ClaudeToolChatRequest,
    exchange: F,
) -> io::Result<ClaudeToolChatOutcome>
where
    F: FnOnce(ClaudeToolChatSession) -> Fut,
    Fut: Future<Output = io::Result<ClaudeToolChatCompletion>>,
{
    let limits = request.limits;
    let requested_model = request.model.clone();
    if request.reasoning_effort.as_deref() == Some("auto") {
        request.reasoning_effort = None;
    }
    let observed = Arc::new(ObservedExecutor {
        executor,
        trace: Mutex::new(Vec::new()),
    });
    let server = ToolRuntimeMcpServer::start(observed.clone(), limits).await?;
    let session = ClaudeToolChatSession {
        request,
        server_name: REPO_SERVER_NAME,
        address: server.address(),
        allowed_tools: server
            .tool_names()
            .map(|tool| format!("mcp__{REPO_SERVER_NAME}__{tool}"))
            .collect(),
        authorization: server.authorization_header().to_owned(),
    };

    let completion = exchange(session).await;
    let calls_used = server.stop_and_count().await;
    let completion = completion?;
    let calls_used = calls_used?;
    let (mut answer, stop_reason) = match completion {
        ClaudeToolChatCompletion::MaxTurns => (
            ClaudeToolChatAnswer {
                turns: limits.max_turns,
                tool_use_count: calls_used,
                ..ClaudeToolChatAnswer::default()
            },
            StopReason::MaxTurns,
        ),
        ClaudeToolChatCompletion::Answer(answer) => {
            let reason = if calls_used >= limits.max_tool_calls {
                StopReason::MaxToolCalls
            } else {
                StopReason::Completed
            };
            (answer, reason)
        }
    };
    if answer.model.as_deref().is_none_or(str::is_empty) {
        answer.model = requested_model;
    }
    let trace = std::mem::take(
        &mut *observed
            .trace
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    );
    Ok(ClaudeToolChatOutcome {
        answer,
        stop_reason,
        calls_used,
        budget_exhausted: !stop_reason.is_completed(),
        trace_available: true,
        trace,
    })
}

struct ObservedExecutor {
    executor: Arc<dyn ToolExecutor>,
    trace: Mutex<Vec<ClaudeToolInvocation>>,
}

impl ToolExecutor for ObservedExecutor {
    fn schemas(&self) -> Vec<ToolSchema> {
        self.executor.schemas()
    }

    fn execute(&self, call: &ToolCall) -> Result<String, ToolError> {
        let result = self.executor.execute(call);
        let (result_size_bytes, ok) = match &result {
            Ok(text) => (text.len(), !tool_result_is_error(text)),
            Err(error) => (format!("[error: {error}]").len(), false),
        };
        self.trace
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ClaudeToolInvocation {
                tool_name: call.name.clone(),
                arguments: call.arguments.clone(),
                result_size_bytes,
                ok,
            });
        result
    }
}
