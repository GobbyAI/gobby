//! The tool host of pipeline `mcp` steps: one daemon-owned in-process call per step.
//!
//! Each call is checked against the run before it is made. The step row must be running in
//! its execution, and the execution's lineage must stay in the run's project; that verified
//! fact travels with the call. The call runs under the scope of the caller that launched the
//! run, which [`RunLaunchers`] supplies, so a run some user launched never runs unbound. Only
//! a tool served in process is called; any other tool answers the gateway's failure value.
//!
//! The agent-spawning check compares the exact names the in-process route dispatches on.
//! When the gateway resolves server aliases, the check moves to the resolved names.

use std::sync::Arc;

use gobby_core::admission::{Caller, verify_run_fact};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_pipelines::executor::{ToolCall, ToolCallFailure, ToolHost, ToolReply};
use serde_json::Value;
use uuid::Uuid;

use crate::mcp::authority::DaemonOwnedAuthority;
use crate::mcp::cancel::{CallEntry, InProcessCall};
use crate::mcp::dispatch::CanonicalCall;

/// The fixed texts of the host's own refusals. None carries a value.
const NO_STEP: &str = "pipeline tool call refused: the call has no step";
const NOT_RUNNING: &str = "pipeline tool call refused: the step is not running in its run";
const RUN_UNREAD: &str = "pipeline tool call refused: the run could not be read";
const LAUNCHER_UNREAD: &str = "pipeline tool call refused: the run's launcher could not be read";
const SESSION_UNREAD: &str = "pipeline tool call refused: the caller session could not be read";

/// The server of the tools that spawn an agent, and those tools.
const SPAWNING_SERVER: &str = "gobby-agents";
const SPAWNING_TOOLS: [&str; 2] = ["spawn_agent", "evaluate_spawn"];
const PARENT_SESSION: &str = "parent_session_id";

/// The launcher of a run could not be read. It carries no text.
pub struct LauncherUnread;

/// The caller that launched each pipeline run.
pub trait RunLaunchers: Send + Sync {
    /// The caller that launched execution `execution_id`.
    fn launcher(&self, execution_id: Uuid) -> BoxFut<'_, Result<Caller, LauncherUnread>>;
}

/// The production [`ToolHost`]: native tools, called in process.
pub struct PipelineToolHost {
    entry: Arc<CallEntry>,
    pool: Arc<Pool>,
    launchers: Arc<dyn RunLaunchers>,
    machine_owner_user_id: Option<String>,
    compat: Option<Arc<crate::mcp::compat_client::CompatClient>>,
}

impl PipelineToolHost {
    /// A host over `entry`. `pool` reads the run and the caller session, `launchers` gives
    /// each run's launching caller, and `machine_owner_user_id` is the owner the daemon
    /// resolved for its machine, bound for an agent launcher.
    pub fn new(
        entry: Arc<CallEntry>,
        pool: Arc<Pool>,
        launchers: Arc<dyn RunLaunchers>,
        machine_owner_user_id: Option<String>,
    ) -> Self {
        Self {
            entry,
            pool,
            launchers,
            machine_owner_user_id,
            compat: None,
        }
    }

    pub fn with_compat(mut self, compat: Arc<crate::mcp::compat_client::CompatClient>) -> Self {
        self.compat = Some(compat);
        self
    }

    async fn checked_call(&self, call: ToolCall) -> Result<ToolReply, ToolCallFailure> {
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
        let launcher = self
            .launchers
            .launcher(call.execution_id)
            .await
            .map_err(|LauncherUnread| refused(LAUNCHER_UNREAD))?;
        let project = fact.project_id().to_owned();
        let caller = match Caller::daemon_owned(
            Some(&launcher),
            self.machine_owner_user_id.clone(),
            Some(call.execution_id.to_string()),
        ) {
            Caller::DaemonOwned {
                launcher,
                pipeline_execution_id,
            } => Caller::DaemonOwned {
                launcher: launcher.with_run_fact(fact),
                pipeline_execution_id,
            },
            other => other,
        };
        let authority =
            DaemonOwnedAuthority::from_caller(&caller).ok_or_else(|| refused(LAUNCHER_UNREAD))?;
        let spawning =
            call.server == SPAWNING_SERVER && SPAWNING_TOOLS.contains(&call.tool.as_str());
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
        let reply = self
            .entry
            .call_in_process(InProcessCall {
                authority,
                session_id: session.as_deref(),
                project_id: Some(&project),
                call: CanonicalCall {
                    server: call.server,
                    tool: call.tool,
                    arguments,
                },
            })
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
