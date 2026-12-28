//! Executor errors and the collaborator seams later pairs fill in.
//!
//! Every seam is a dyn-compatible trait whose async methods return a [`BoxFuture`]. Python
//! constructs some collaborators unconditionally and treats others as optional; the
//! [`super::Executor`] constructor takes the unconditional ones and its builders add the rest.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use gobby_core::domain_error::DomainError;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::executions::{PipelineExecution, StepExecution};

/// A boxed, sendable future returned by every async seam.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `ApprovalRequired(execution_id, step_id, token, message)` (`pipeline_state.py:206-227`).
///
/// Raised by the approval gate to pause a run. The executor and the nested handler pass it
/// through untouched: the run is not marked failed (`pipeline_executor.py:815-817`,
/// `pipeline_executor_steps.py:338`). `Debug` never prints the token.
#[derive(Clone, PartialEq, Eq)]
pub struct ApprovalRequired {
    pub execution_id: Uuid,
    pub step_id: String,
    pub token: String,
    pub message: String,
}

impl fmt::Debug for ApprovalRequired {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApprovalRequired")
            .field("execution_id", &self.execution_id)
            .field("step_id", &self.step_id)
            .field("token", &format_args!("<redacted>"))
            .field("message", &self.message)
            .finish()
    }
}

impl fmt::Display for ApprovalRequired {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Approval required for step '{}' in execution '{}': {}",
            self.step_id, self.execution_id, self.message
        )
    }
}

/// Why an execution stopped with an error. `Display` is Python's `str(e)` for the matching
/// exception, which is also the text the failure handler persists. That text can carry
/// rendered step values (a failed exec step's stderr), so `Debug` prints only the variant.
pub enum ExecError {
    /// Python `ValueError`: the disabled, missing-execution, terminal-resume and
    /// already-resuming refusals, and render failures.
    Invalid(String),
    /// Python `RuntimeError`: the depth, cycle and missing-loader refusals.
    Runtime(String),
    /// Python `PipelineStepError`: a failed step or the failed-steps safety net.
    StepFailed(String),
    /// Python `PipelineStepRefusal`: a guard refusal. It fails the run like a step error,
    /// but the nested handler re-raises it instead of wrapping it (`steps.py:338`).
    StepRefusal(String),
    /// The approval gate paused the run.
    ApprovalRequired(ApprovalRequired),
    /// A storage call failed.
    Store(DomainError),
    /// Any other collaborator failure, propagated with its own text and no prefix.
    Host(String),
}

impl fmt::Debug for ExecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let variant = match self {
            Self::Invalid(_) => "Invalid",
            Self::Runtime(_) => "Runtime",
            Self::StepFailed(_) => "StepFailed",
            Self::StepRefusal(_) => "StepRefusal",
            Self::Host(_) => "Host",
            Self::ApprovalRequired(approval) => {
                return formatter
                    .debug_tuple("ApprovalRequired")
                    .field(approval)
                    .finish();
            }
            Self::Store(error) => return formatter.debug_tuple("Store").field(error).finish(),
        };
        formatter
            .debug_tuple(variant)
            .field(&format_args!("<redacted>"))
            .finish()
    }
}

impl fmt::Display for ExecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message)
            | Self::Runtime(message)
            | Self::StepFailed(message)
            | Self::StepRefusal(message)
            | Self::Host(message) => formatter.write_str(message),
            Self::ApprovalRequired(approval) => write!(formatter, "{approval}"),
            Self::Store(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ExecError {}

impl From<DomainError> for ExecError {
    fn from(error: DomainError) -> Self {
        Self::Store(error)
    }
}

/// The approval check run after a step goes to RUNNING and before it executes
/// (`pipeline_executor.py:667-669`, `ApprovalManager.check_approval_gate`).
///
/// Required: there is deliberately no no-op implementation, because a gate that always
/// passes would run an `approval.required` step unapproved.
pub trait ApprovalGate: Send + Sync {
    /// `Ok(())` lets the step run; [`ExecError::ApprovalRequired`] pauses the run.
    fn check<'a>(
        &'a self,
        step: &'a Value,
        execution: &'a PipelineExecution,
        step_execution: &'a StepExecution,
        pipeline: &'a Value,
    ) -> BoxFuture<'a, Result<(), ExecError>>;
}

/// Loads a pipeline definition for `invoke_pipeline` (`PipelineLoader.load_pipeline`).
pub trait PipelineLoader: Send + Sync {
    /// The normalized definition, `Ok(None)` when it does not exist, or the load error text.
    fn load_pipeline<'a>(
        &'a self,
        name: &'a str,
        project_id: Uuid,
    ) -> BoxFuture<'a, Result<Option<Value>, String>>;
}

/// The pipeline event callback (`pipeline_executor_events.py:18-34`). The executor swallows
/// every error it returns.
pub trait PipelineEvents: Send + Sync {
    fn emit<'a>(
        &'a self,
        event: &'a str,
        execution_id: Uuid,
        payload: Map<String, Value>,
    ) -> BoxFuture<'a, Result<(), String>>;
}

/// A session row as the executor sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: Uuid,
    pub parent_session_id: Option<Uuid>,
}

/// `session_manager.register(external_id=..., machine_id=None, source="pipeline",
/// project_id=..., parent_session_id=..., agent_depth=0)` (`pipeline_executor.py:455-463`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterSession {
    pub external_id: String,
    pub source: String,
    pub project_id: Uuid,
    pub parent_session_id: Uuid,
    pub agent_depth: i32,
}

/// The session manager used for the top-level run's child session
/// (`pipeline_executor.py:437-495`, `pipeline_executor_events.py:81-105`). Every failure is
/// fail-open: setup failures keep the caller's session, close failures are ignored.
pub trait PipelineSessions: Send + Sync {
    fn find_by_external_id<'a>(
        &'a self,
        external_id: &'a str,
        project_id: Uuid,
        source: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>>;

    /// The most recently updated live session with this external id and source, in any
    /// project (`SessionManager.find_active_by_external_id`, `storage/sessions/
    /// _discovery.py:74-103`): what a rejected or expired run closes
    /// (`storage/pipelines.py:42-56`).
    fn find_active_by_external_id<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>>;

    fn register(&self, request: RegisterSession) -> BoxFuture<'_, Result<SessionRecord, String>>;

    /// Registers the cron parent session under the daemon's system session.
    fn register_cron(&self, _: RegisterSession) -> BoxFuture<'_, Result<SessionRecord, String>> {
        Box::pin(async { Err("Cron session registration is unavailable".to_owned()) })
    }

    /// Sets the session variable `_agent_type` to `pipeline` (best effort).
    fn mark_pipeline_agent_type(&self, session_id: Uuid) -> BoxFuture<'_, Result<(), String>>;

    /// `update_status(session_id, "deleted")`.
    fn close(&self, session_id: Uuid) -> BoxFuture<'_, Result<(), String>>;
}

/// The project checkout the run executes for (`pipeline_executor.py:520-538`). Missing
/// values and errors fall back to no project path and the branch `main`.
pub trait ProjectContext: Send + Sync {
    fn project_path(&self, project_id: Uuid) -> BoxFuture<'_, Option<String>>;

    fn current_branch<'a>(&'a self, project_path: &'a str) -> BoxFuture<'a, Option<String>>;
}

/// Completion delivery owned by a later pair: the webhook notifier and the completion
/// registry (`pipeline_executor.py:778-795, 870-888`). The executor fixes the call order:
/// success runs the status write, `webhook_completed`, the `pipeline_completed` event,
/// `notify_completion` and the session close; failure runs the step and execution writes,
/// `webhook_failed`, the `pipeline_failed` event, `notify_completion` and the session close.
/// An approval pause runs the step and execution writes, `webhook_approval_pending` and the
/// `approval_required` event.
pub trait CompletionDelivery: Send + Sync {
    /// `notify_approval_pending(execution, step_id, token, message, pipeline)`
    /// (`pipeline/gatekeeper.py:133-148`). `execution` is the record read before the pause,
    /// so its status is still running. The implementation must never log `token`.
    fn webhook_approval_pending<'a>(
        &'a self,
        execution: &'a PipelineExecution,
        pipeline: &'a Value,
        step_id: &'a str,
        token: &'a str,
        message: &'a str,
    ) -> BoxFuture<'a, ()>;

    fn webhook_completed<'a>(
        &'a self,
        execution: &'a PipelineExecution,
        pipeline: &'a Value,
    ) -> BoxFuture<'a, ()>;

    fn webhook_failed<'a>(
        &'a self,
        execution: &'a PipelineExecution,
        pipeline: &'a Value,
        error: &'a str,
    ) -> BoxFuture<'a, ()>;

    /// `_notify_completion(execution_id, status, pipeline_name, outputs=..., error=...)`.
    fn notify_completion<'a>(
        &'a self,
        execution_id: Uuid,
        status: &'a str,
        pipeline_name: &'a str,
        outputs: Option<&'a Map<String, Value>>,
        error: Option<&'a str>,
    ) -> BoxFuture<'a, ()>;
}
