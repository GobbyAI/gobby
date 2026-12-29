//! The tool host of pipeline `mcp` steps: one daemon-owned in-process call per step.
//!
//! Each call is checked against the run before it is made. The step row must be running in
//! its execution, and the execution's lineage must stay in the run's project; that verified
//! fact travels with the call. The call runs under the scope of the caller that launched the
//! run, which [`RunLaunchers`] supplies, so a run some user launched never runs unbound.
//! The compatibility worker receives that same daemon-owned authority for a proxied tool.
//!
//! The agent-spawning check compares the exact names the in-process route dispatches on.
//! When the gateway resolves server aliases, the check moves to the resolved names.

use std::sync::Arc;

use gobby_core::admission::{Caller, verify_run_fact};
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_pipelines::executions::{ExecutionStore, pipeline_execution_definition_json};
use gobby_pipelines::executor::{MemoryStepAudit, ToolCall, ToolCallFailure, ToolHost, ToolReply};
use serde_json::Value;
use uuid::Uuid;

use crate::mcp::authority::DaemonOwnedAuthority;
use crate::mcp::call_tool::failure;
use crate::mcp::cancel::{CallEntry, InProcessCall};
use crate::mcp::dispatch::CanonicalCall;
use crate::mcp::in_process::{daemon_owned_proxy, proxy_request};

/// The fixed texts of the host's own refusals. None carries a value.
const NO_STEP: &str = "pipeline tool call refused: the call has no step";
const NOT_RUNNING: &str = "pipeline tool call refused: the step is not running in its run";
const RUN_UNREAD: &str = "pipeline tool call refused: the run could not be read";
const LAUNCHER_UNREAD: &str = "pipeline tool call refused: the run's launcher could not be read";
const SESSION_UNREAD: &str = "pipeline tool call refused: the caller session could not be read";
const LEASE_LOST: &str = "pipeline tool call refused: the runtime lease is no longer active";
const OPERATOR_REFUSED: &str = "Caller is not permitted to message the operator on this channel";

/// The server of the tools that spawn an agent, and those tools.
const SPAWNING_SERVER: &str = "gobby-agents";
const SPAWNING_TOOLS: [&str; 2] = ["spawn_agent", "evaluate_spawn"];
const PARENT_SESSION: &str = "parent_session_id";

/// The launcher of a run could not be read. It carries no text.
pub struct LauncherUnread;

/// The caller that launched each pipeline run.
pub trait RunLaunchers: Send + Sync {
    /// The original verified scope of the execution in the given project.
    fn launcher(
        &self,
        execution_id: Uuid,
        project_id: Uuid,
    ) -> BoxFut<'_, Result<LauncherScope, LauncherUnread>>;
}

struct StoredRunLaunchers {
    store: ExecutionStore,
    machine_id: Uuid,
}

impl RunLaunchers for StoredRunLaunchers {
    fn launcher(
        &self,
        execution_id: Uuid,
        project_id: Uuid,
    ) -> BoxFut<'_, Result<LauncherScope, LauncherUnread>> {
        Box::pin(async move {
            self.store
                .verified_launcher(execution_id, project_id, self.machine_id)
                .await
                .map_err(|_| LauncherUnread)
        })
    }
}

/// The production [`ToolHost`]: native tools, called in process.
pub struct PipelineToolHost {
    entry: Arc<CallEntry>,
    pool: Arc<Pool>,
    launchers: Arc<dyn RunLaunchers>,
    compat: Option<Arc<crate::mcp::compat_client::CompatClient>>,
}

impl PipelineToolHost {
    /// A host over `entry`. The pool verifies the running step and reads the caller
    /// session. `launchers` resolves the run's original scope.
    pub fn new(entry: Arc<CallEntry>, pool: Arc<Pool>, launchers: Arc<dyn RunLaunchers>) -> Self {
        Self {
            entry,
            pool,
            launchers,
            compat: None,
        }
    }

    pub fn native(entry: Arc<CallEntry>, pool: Arc<Pool>, machine_id: Uuid) -> Self {
        let store = ExecutionStore::new(Arc::clone(&pool), None);
        Self::new(
            entry,
            pool,
            Arc::new(StoredRunLaunchers { store, machine_id }),
        )
    }

    pub fn with_compat(mut self, compat: Arc<crate::mcp::compat_client::CompatClient>) -> Self {
        self.compat = Some(compat);
        self
    }

    async fn checked_call(&self, call: ToolCall) -> Result<ToolReply, ToolCallFailure> {
        let lease = self.pool.effective_capture();
        let refused = |text: &str| ToolCallFailure::Failed(text.to_owned());
        let row = call.step_execution_id.ok_or_else(|| refused(NO_STEP))?;
        let fact = verify_run_fact(
            &self.pool,
            &call.execution_id.to_string(),
            i64::from(row),
            &call.project_id.to_string(),
        )
        .await
        .map_err(|_| refused(RUN_UNREAD))?
        .ok_or_else(|| refused(NOT_RUNNING))?;
        let project = fact.project_id().to_owned();
        let (server, native) = self.entry.pipeline_tool_route(&call.server, &call.tool);
        let spawning = server == SPAWNING_SERVER && SPAWNING_TOOLS.contains(&call.tool.as_str());
        let session = match call.session_id {
            None => None,
            Some(id) => match self.session_exists(id).await {
                Err(()) => return Err(refused(SESSION_UNREAD)),
                Ok(true) => Some(id.to_string()),
                Ok(false) if spawning => return Err(ToolCallFailure::CallerUnresolved),
                Ok(false) => None,
            },
        };
        // The gateway fills a required `session_id` or `project_id` from the call's scope;
        // only an agent spawn's missing or falsy parent is filled here
        // (`tool_execution.py:201-214`).
        let mut arguments = call.arguments;
        if spawning
            && let Some(session) = &session
            && falsy(arguments.get(PARENT_SESSION))
        {
            arguments.insert(PARENT_SESSION.into(), session.as_str().into());
        }
        let compat = self.compat.as_deref().filter(|_| !native);
        if (native || compat.is_some())
            && server == "gobby-communications"
            && matches!(
                call.tool.as_str(),
                "send_operator_message" | "send_operator_attachment" | "compose_status_report"
            )
        {
            let snapshot = pipeline_execution_definition_json(&self.pool, call.execution_id)
                .await
                .map_err(|_| refused(RUN_UNREAD))?;
            let granted = snapshot
                .and_then(|json| serde_json::from_str::<Value>(&json).ok())
                .and_then(|definition| {
                    definition
                        .get("operator_messaging")
                        .and_then(Value::as_bool)
                })
                == Some(true);
            if !granted {
                return Ok(ToolReply::Value(failure(OPERATOR_REFUSED)));
            }
        }
        let launcher = self
            .launchers
            .launcher(call.execution_id, call.project_id)
            .await
            .map_err(|LauncherUnread| refused(LAUNCHER_UNREAD))?;
        let caller = Caller::DaemonOwned {
            launcher: launcher.with_run_fact(fact),
            pipeline_execution_id: Some(call.execution_id.to_string()),
        };
        let authority =
            DaemonOwnedAuthority::from_caller(&caller).ok_or_else(|| refused(LAUNCHER_UNREAD))?;
        if !lease.is_current() || lease.refused() {
            lease.note_refused();
            return Err(refused(LEASE_LOST));
        }
        if let Some(compat) = compat {
            let request = proxy_request((&server, &call.tool), arguments, session, Some(project));
            let reply = daemon_owned_proxy(compat, &authority, request)
                .await
                .map_err(|_| refused("pipeline tool call failed at the compatibility worker"))?;
            return Ok(ToolReply::Value(reply));
        }
        let reply = self
            .entry
            .call_in_process_with_memory_audit(
                InProcessCall {
                    authority,
                    session_id: session.as_deref(),
                    project_id: Some(&project),
                    call: CanonicalCall {
                        server,
                        tool: call.tool,
                        arguments,
                    },
                },
                native.then(|| MemoryStepAudit::new(Arc::clone(&self.pool), row)),
            )
            .await;
        Ok(ToolReply::Value(reply))
    }

    /// Whether the session row `id` exists; `Err` when it could not be read.
    async fn session_exists(&self, id: Uuid) -> Result<bool, ()> {
        let client = self.pool.get().await.map_err(|_| ())?;
        let row = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1)",
                &[&id],
            )
            .await
            .map_err(|_| ())?;
        row.try_get(0).map_err(|_| ())
    }
}

/// Python's falsiness of an argument, absent included.
fn falsy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => !flag,
        Some(Value::Number(number)) => number.as_f64() == Some(0.0),
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Object(fields)) => fields.is_empty(),
    }
}

impl ToolHost for PipelineToolHost {
    fn call(&self, call: ToolCall) -> BoxFut<'_, Result<ToolReply, ToolCallFailure>> {
        Box::pin(self.checked_call(call))
    }
}
