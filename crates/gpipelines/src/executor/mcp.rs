//! The `mcp` step handler and its tool seam.
//!
//! Mirrors `execute_mcp_step` (`src/gobby/workflows/pipeline/handlers.py:25-149`). The schema
//! prefetch (`:87-102`) is not ported: in production it always fails and its answer is unused.

use std::fmt;

use serde_json::{Map, Value};
use uuid::Uuid;

use super::Run;
use super::host::{BoxFuture, ExecError};
use super::steps::step_id;

/// One tool call of a step.
///
/// `project_id`, `execution_id`, `step_execution_id` and `session_id` come from the persisted
/// run. They are context only: they say who calls, not what may be called. `Debug` never prints
/// the arguments.
#[derive(Clone, PartialEq)]
pub struct ToolCall {
    /// The server as the definition names it, never rendered.
    pub server: String,
    /// The tool as the definition names it, never rendered.
    pub tool: String,
    /// The rendered arguments; empty when the step has none.
    pub arguments: Map<String, Value>,
    /// The project of the run's execution row.
    pub project_id: Uuid,
    /// The run's own execution; a nested run names itself, not its parent.
    pub execution_id: Uuid,
    /// The running step row.
    pub step_execution_id: Option<i32>,
    /// The session the run executes under: its child session, or the caller's.
    pub session_id: Option<Uuid>,
}

impl fmt::Debug for ToolCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolCall")
            .field("server", &self.server)
            .field("tool", &self.tool)
            .field("arguments", &format_args!("<redacted>"))
            .field("project_id", &self.project_id)
            .field("execution_id", &self.execution_id)
            .field("step_execution_id", &self.step_execution_id)
            .field("session_id", &self.session_id)
            .finish()
    }
}

/// What a tool answered. The host says which kind it is, because a plain object can look like
/// an SDK result. `Debug` prints only the variant.
#[derive(Clone, PartialEq)]
pub enum ToolReply {
    /// An internal tool's reply, unchanged.
    Value(Value),
    /// An external server's `CallToolResult`.
    Sdk(SdkReply),
}

impl fmt::Debug for ToolReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(_) => formatter
                .debug_tuple("Value")
                .field(&format_args!("<redacted>"))
                .finish(),
            Self::Sdk(reply) => formatter.debug_tuple("Sdk").field(reply).finish(),
        }
    }
}

/// The parts of a `CallToolResult` a step reads. `Debug` prints only `is_error`.
#[derive(Clone, PartialEq)]
pub struct SdkReply {
    /// The text of each text content item, in order. Other items are left out, as in Python.
    pub text: Vec<String>,
    pub is_error: bool,
    pub structured_content: Option<Value>,
}

impl fmt::Debug for SdkReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SdkReply")
            .field("is_error", &self.is_error)
            .finish_non_exhaustive()
    }
}

/// Why a call has no reply. `Debug` prints only the variant.
#[derive(Clone, PartialEq, Eq)]
pub enum ToolCallFailure {
    /// The host needs the caller's session for this call and it does not resolve. Nothing was
    /// called.
    CallerUnresolved,
    /// The tool proxy is not available. Nothing was called.
    Unavailable,
    /// Any other failure, with the text the step stores.
    Failed(String),
}

impl fmt::Debug for ToolCallFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CallerUnresolved => formatter.write_str("CallerUnresolved"),
            Self::Unavailable => formatter.write_str("Unavailable"),
            Self::Failed(_) => formatter
                .debug_tuple("Failed")
                .field(&format_args!("<redacted>"))
                .finish(),
        }
    }
}

/// The tool proxy's `call_tool(server, tool, arguments, session_id=..., enforce_workflow=False)`
/// (`handlers.py:103-109`).
///
/// **One attempt.** An implementation makes each call once and never retries it. When it cannot
/// tell whether the tool ran, it answers [`ToolCallFailure::Failed`] with a fixed text that says
/// so.
///
/// **Calls can repeat.** The executor neither retries nor deduplicates, but a resumed run calls
/// the tool of an interrupted step again, and resuming a *failed* run starts over from its first
/// step: every call is repeated, including those that completed. A repeated call has the same
/// `execution_id` and `step_execution_id`. Its arguments are rendered again, so they are the
/// same unless a step output they read has changed. A tool that must not act twice needs a key
/// in its arguments; `invocation_id` in the step context is the same on every resume.
///
/// **Identity is context.** As in Python, no scope restriction is applied: a step may call any
/// tool, with arguments that name any project. The ids in [`ToolCall`] say who calls. No answer
/// may depend on the project, and no failure may be answered because of it.
/// [`ToolCallFailure::CallerUnresolved`] is about an unknown session only, and the host alone
/// decides which calls need a known one. A session lookup that fails is
/// [`ToolCallFailure::Failed`], not an unknown session.
///
/// **A daemon-owned call.** The host runs no tool rules and no after-tool workflow for it, never
/// offloads its reply, and gives it no credential of the request that launched the run. The call
/// runs under the scope of the user who launched the run. [`ToolCall`] does not carry that scope,
/// so the host must get it from the launch. As the tool proxy does, the host fills a missing
/// `session_id`, `project_id` or, for a tool that spawns an agent, `parent_session_id` argument.
///
/// **A refusal is a reply.** An argument or tool refusal that the proxy reports as an object is
/// a [`ToolReply::Value`], unchanged: the step reads its `success`, `error` and `code` keys.
///
/// **Cancellation.** The executor sets no deadline. Dropping the returned future abandons the
/// call; whether the tool stops depends on the tool.
///
/// **Never logged.** Arguments, replies and failure texts can hold secrets, so an implementation
/// must not log them. The step stores a failure text as it is, and it is delivered with the
/// failed run.
pub trait ToolHost: Send + Sync {
    /// The tool's reply, unchanged.
    fn call(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolReply, ToolCallFailure>>;
}

/// Run one rendered mcp step of `run` and return its output.
pub(super) async fn run_mcp_step(
    host: Option<&dyn ToolHost>,
    rendered: &Value,
    run: &Run<'_>,
) -> Result<Value, ExecError> {
    if host.is_none() {
        return Err(ExecError::Runtime(format!(
            "MCP step {} requires tool_proxy_getter but none configured",
            step_id(rendered)
        )));
    }
    // RED: the host is never asked.
    let _ = run;
    Err(ExecError::Host("mcp step placeholder".to_owned()))
}
