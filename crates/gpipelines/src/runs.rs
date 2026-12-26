//! Run control over the pipeline executor: run, resume, cancel and fail.
//!
//! Mirrors `src/gobby/mcp_proxy/tools/workflows/_pipeline_execution.py` and the completion
//! subscription of `_pipelines.py:304-353`. Runs go on in the background. A reply is Python's
//! reply object; an `Err` is a storage fault Python would raise.
//!
//! Two recorded differences. Every failed run resumes alike, so `runbook_resume_refused` does not
//! exist here. The caller is subscribed before the run starts, so a run that ends at once still
//! finds its subscriber.
//!
//! Nothing here is wired into the daemon yet.

use std::fmt;
use std::sync::Arc;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::executor::{BoxFuture, CompletionDelivery, Executor, PipelineLoader, PipelineSessions};

/// An agent run a cancel would stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildRun {
    pub id: Uuid,
    pub machine_id: Uuid,
}

/// What run control needs from the session and agent families.
pub trait RunHost: Send + Sync {
    /// The session's ancestors from the root, ending with the session itself.
    fn lineage(&self, session_id: Uuid) -> BoxFuture<'_, Result<Vec<Uuid>, String>>;

    /// The machine a session belongs to, or `None` when the session does not exist.
    fn session_machine(&self, session_id: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, String>>;

    /// The running and pending agent runs a session spawned.
    fn child_runs(&self, session_id: Uuid) -> BoxFuture<'_, Result<Vec<ChildRun>, String>>;

    /// Kills one agent run.
    fn kill(&self, run_id: Uuid) -> BoxFuture<'_, Result<(), String>>;
}

/// The bound caller of a cancel.
pub trait MachineOwner: Send + Sync {
    /// `Err` holds the refusal code: `machine_not_owned` or `machine_not_found`.
    fn require_owned(&self, machine_id: Uuid) -> BoxFuture<'_, Result<(), &'static str>>;
}

/// A launch of one pipeline by name.
pub struct RunRequest {
    pub name: String,
    pub inputs: Map<String, Value>,
    pub project_id: Uuid,
    pub session_id: Option<Uuid>,
    /// Kept on the row and added to the completion notice.
    pub continuation_prompt: Option<String>,
    pub launcher: LauncherScope,
}

/// A resume of one failed execution.
pub struct ResumeRequest {
    pub execution_id: Uuid,
    pub project_id: Uuid,
    /// The session that resumes; the execution's own when `None`.
    pub session_id: Option<Uuid>,
    /// The step to resume from; the first failed one when `None`.
    pub from_step: Option<String>,
    pub launcher: LauncherScope,
}

/// The collaborators of [`RunControl`].
pub struct RunPorts {
    pub executor: Executor,
    pub loader: Arc<dyn PipelineLoader>,
    pub sessions: Arc<dyn PipelineSessions>,
    pub delivery: Arc<dyn CompletionDelivery>,
    pub host: Arc<dyn RunHost>,
}

/// Starts, resumes and cancels pipeline runs, and owns the ones it started.
pub struct RunControl {
    _ports: RunPorts,
}

impl fmt::Debug for RunControl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("RunControl").finish_non_exhaustive()
    }
}

/// The reply of the `fail_pipeline` guard tool: the step that calls it fails with `message`.
pub fn fail(_message: &str) -> Value {
    json!({})
}

fn unwritten() -> DomainError {
    DomainError::new(DomainErrorClass::Internal, "run control is not written")
}

impl RunControl {
    pub fn new(_pool: Arc<Pool>, ports: RunPorts) -> Self {
        Self { _ports: ports }
    }

    /// Starts a pipeline and answers at once with its execution id.
    pub async fn run(&self, _request: RunRequest) -> Result<Value, DomainError> {
        Err(unwritten())
    }

    /// Resumes a failed execution from its failure point, on the definition it was launched with.
    pub async fn resume(&self, _request: ResumeRequest) -> Result<Value, DomainError> {
        Err(unwritten())
    }

    /// Cancels an execution and kills the agents it spawned. A bound caller that does not own the
    /// execution and every one of those agents is refused before anything changes.
    pub async fn cancel(
        &self,
        _execution_id: Uuid,
        _caller: Option<&dyn MachineOwner>,
    ) -> Result<Value, DomainError> {
        Err(unwritten())
    }

    /// Subscribes a session and its ancestors to an execution's completion. An execution that
    /// ended before the subscription was stored is delivered now.
    pub async fn subscribe(
        &self,
        _execution_id: Uuid,
        _session_id: Uuid,
    ) -> Result<(), DomainError> {
        Err(unwritten())
    }

    /// Whether a run this control started is still going.
    pub fn is_active(&self, _execution_id: Uuid) -> bool {
        false
    }

    /// Drops every run this control started, and returns when none is left. Their rows stay as
    /// they are for restart recovery.
    pub async fn stop(&self) {}
}
