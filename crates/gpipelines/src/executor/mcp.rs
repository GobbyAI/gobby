//! The `mcp` step handler and its tool seam.
//!
//! Mirrors `execute_mcp_step` (`src/gobby/workflows/pipeline/handlers.py:25-149`). The schema
//! prefetch (`:87-102`) is not ported: in production it always fails and its answer is unused.

use std::fmt;
use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::Run;
use super::context::{python_str, truthy};
use super::host::{BoxFuture, ExecError};
use super::steps::step_id;
use crate::executions::ExecutionStore;
use crate::model;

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
    /// The caller scope of the request that launched the run.
    pub launcher: LauncherScope,
}

/// A call that writes a memory, which the step row must name before the call is made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryWrite {
    /// The memory the call will change, resolved to its id; `None` when it creates one.
    pub target: Option<Uuid>,
}

/// The audit destination of a native Memory call whose running step was verified.
pub struct MemoryStepAudit {
    store: ExecutionStore,
    step: i32,
}

impl MemoryStepAudit {
    pub fn new(pool: Arc<Pool>, step: i32) -> Self {
        Self {
            store: ExecutionStore::new(pool, None),
            step,
        }
    }

    pub async fn open(
        &self,
        server: &str,
        tool: &str,
        target: Option<Uuid>,
    ) -> Result<(), DomainError> {
        open_memory_write(&self.store, self.step, server, tool, target).await
    }

    pub async fn settle(&self, reply: &Value, target: Option<Uuid>) {
        let settled = value_settlement(Some(reply), target);
        // A lost settlement leaves the outcome unknown.
        let _ = self.store.settle_memory_write(self.step, &settled).await;
    }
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
/// **Identity is context.** The ids in [`ToolCall`] say who calls. As in Python, the executor
/// adds no filter on the caller's project, and an implementation must not add one: a step may
/// call any tool, with arguments that name any project. The host still resolves the call in its
/// project, and the authorization that applies to every caller of a tool applies here too.
/// [`ToolCallFailure::CallerUnresolved`] is about an unknown session only, and the host alone
/// decides which calls need a known one. A session lookup that fails is
/// [`ToolCallFailure::Failed`], not an unknown session.
///
/// **A daemon-owned call.** The host runs no tool rules and no after-tool workflow for it, never
/// offloads its reply, and gives it no credential of the request that launched the run. The call
/// runs under the scope of the user who launched the run, [`ToolCall::launcher`]. As the tool
/// proxy does, the host fills a missing `session_id`, `project_id` or, for a tool that spawns an
/// agent, `parent_session_id` argument.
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
    /// Whether `call` writes a memory, and which one. The step records the answer on its row
    /// before it makes the call. A target that cannot be resolved is a failure, so the call is
    /// not made.
    fn memory_write<'a>(
        &'a self,
        _call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<Option<MemoryWrite>, ToolCallFailure>> {
        Box::pin(async { Ok(None) })
    }

    /// The tool's reply, unchanged.
    fn call(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolReply, ToolCallFailure>>;
}

/// Run one rendered mcp step of `run` and return its output.
pub(super) async fn run_mcp_step(
    host: Option<&dyn ToolHost>,
    store: &ExecutionStore,
    rendered: &Value,
    run: &Run<'_>,
) -> Result<Value, ExecError> {
    let Some(host) = host else {
        return Err(ExecError::Runtime(format!(
            "MCP step {} requires tool_proxy_getter but none configured",
            step_id(rendered)
        )));
    };
    // Python's definition is typed, so it refuses a malformed block when it loads.
    let block = model::mcp(rendered["mcp"].clone())
        .map_err(|error| ExecError::Invalid(error.to_string()))?;
    let text = |field: &str| block[field].as_str().unwrap_or_default().to_owned();
    let (server, tool) = (text("server"), text("tool"));
    let failed = |error: &str| {
        ExecError::StepFailed(format!(
            "MCP step {} failed: {server}:{tool} returned error: {error}",
            step_id(rendered)
        ))
    };
    let call = ToolCall {
        server: server.clone(),
        tool: tool.clone(),
        arguments: block["arguments"].as_object().cloned().unwrap_or_default(),
        project_id: run.execution.project_id,
        execution_id: run.execution.id,
        step_execution_id: run.running_step,
        session_id: run.sessions.pipeline,
        launcher: run.launcher.clone(),
    };
    let write = host.memory_write(&call).await.map_err(call_error)?;
    let audited = match (&write, run.running_step) {
        (Some(write), Some(step)) => {
            open_memory_write(store, step, &server, &tool, write.target).await?;
            Some((step, write.target))
        }
        (Some(_), None) => {
            return Err(ExecError::Runtime(
                "a memory write needs a step row to name it".to_owned(),
            ));
        }
        (None, _) => None,
    };
    let reply = host.call(call).await;
    if let Some((step, target)) = audited {
        settle_memory_write(store, step, &reply, target).await;
    }
    let mut fields = match reply.map_err(call_error)? {
        ToolReply::Sdk(reply) => return sdk_output(reply).map_err(|text| failed(&text)),
        ToolReply::Value(Value::Object(fields)) => fields,
        ToolReply::Value(other) => return Ok(other),
    };
    if is_failure(&fields) {
        let error = fields.get("error").unwrap_or(&Value::Null);
        let error = if truthy(error) {
            error.clone()
        } else {
            json!("Unknown MCP tool error")
        };
        if block["on_refused"] == "record"
            && fields.get("code").is_some_and(|code| code == "forbidden")
        {
            return Ok(json!({"refused": {"code": "forbidden", "error": error}}));
        }
        return Err(failed(&python_str(&error)));
    }
    // `remove` would move the last key into the gap.
    fields.shift_remove("success");
    Ok(Value::Object(fields))
}

/// The error a step fails with when its call has no reply.
fn call_error(failure: ToolCallFailure) -> ExecError {
    match failure {
        ToolCallFailure::CallerUnresolved => ExecError::Runtime(
            "spawnable_agents: pipeline caller session cannot be resolved".to_owned(),
        ),
        ToolCallFailure::Unavailable => {
            ExecError::Runtime("tool_proxy_getter returned None".to_owned())
        }
        ToolCallFailure::Failed(text) => ExecError::Host(text),
    }
}

/// Whether an internal tool's reply reports a failure. Only the booleans count: `0` is not a
/// false `success`, and `1` is not a true one.
fn is_failure(fields: &Map<String, Value>) -> bool {
    let success = fields.get("success").and_then(Value::as_bool);
    let error = fields.get("error").is_some_and(|error| !error.is_null());
    success == Some(false) || (error && success != Some(true))
}

async fn open_memory_write(
    store: &ExecutionStore,
    step: i32,
    server: &str,
    tool: &str,
    target: Option<Uuid>,
) -> Result<(), DomainError> {
    let entry = json!({"server": server, "tool": tool, "target": target,
                       "outcome": "unknown", "memory_id": null});
    store.open_memory_write(step, &entry).await
}

async fn settle_memory_write(
    store: &ExecutionStore,
    step: i32,
    reply: &Result<ToolReply, ToolCallFailure>,
    target: Option<Uuid>,
) {
    if let Some(settled) = settlement(reply, target) {
        // A lost settlement leaves the outcome unknown.
        let _ = store.settle_memory_write(step, &settled).await;
    }
}

/// What a memory write's entry says after its call, or `None` when that is not known.
fn settlement(reply: &Result<ToolReply, ToolCallFailure>, target: Option<Uuid>) -> Option<Value> {
    match reply {
        // The host cannot always tell whether the tool ran.
        Err(ToolCallFailure::Failed(_)) => None,
        Err(_) => Some(json!({"outcome": "failed"})),
        Ok(ToolReply::Sdk(reply)) if reply.is_error => Some(json!({"outcome": "failed"})),
        Ok(ToolReply::Value(value)) => Some(value_settlement(Some(value), target)),
        Ok(ToolReply::Sdk(_)) => Some(value_settlement(None, target)),
    }
}

fn value_settlement(reply: Option<&Value>, target: Option<Uuid>) -> Value {
    let mut memory_id = json!(target);
    let mut outcome = "written";
    if let Some(Value::Object(fields)) = reply {
        if is_failure(fields) {
            return json!({"outcome": "failed"});
        }
        if fields.get("skipped") == Some(&Value::Bool(true)) {
            outcome = "skipped";
        }
        if let Some(id) = fields.get("memory").and_then(|memory| memory.get("id")) {
            memory_id = id.clone();
        }
    }
    json!({"outcome": outcome, "memory_id": memory_id})
}

/// The step output of an SDK result, or its text when it is an error (`handlers.py:116-126`).
fn sdk_output(reply: SdkReply) -> Result<Value, String> {
    let text = reply.text.join("\n");
    if reply.is_error {
        return Err(text);
    }
    let mut output = json!({"result": text});
    if let Some(content) = reply
        .structured_content
        .filter(|content| !content.is_null())
    {
        output["structured_content"] = content;
    }
    Ok(output)
}
