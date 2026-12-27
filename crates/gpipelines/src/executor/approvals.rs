//! Approval gates: the persisted token gate, the single-use approve and reject decisions
//! and one approval expiry pass.
//!
//! Mirrors `ApprovalManager` (`src/gobby/workflows/pipeline/gatekeeper.py:43-247`),
//! `close_pipeline_child_session` (`src/gobby/storage/pipelines.py:42-56`) and the body of
//! the expiry loop (`src/gobby/runner_maintenance/storage_hygiene.py:168-209`).
//!
//! The decisions are free functions over a store, because Python also decides without an
//! executor. A refusal's `Display` text names the token the caller sent, as Python's does,
//! and that token can still be live: callers never log it.

use std::fmt;
use std::sync::Arc;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use gobby_core::domain_error::DomainError;
use gobby_core::mcp::LauncherScope;
use rand::{RngCore, rngs::OsRng};
use serde_json::Value;
use uuid::Uuid;

use super::context::{python_str, truthy};
use super::fields;
use super::host::{
    ApprovalGate, ApprovalRequired, BoxFuture, CompletionDelivery, ExecError, PipelineEvents,
    PipelineSessions,
};
use crate::executions::{
    ExecutionStatus, ExecutionStore, PipelineExecution, StepExecution, StepStatus, StepUpdate,
};

/// Random bytes in one approval token.
const TOKEN_BYTES: usize = 24;
/// The session source of a pipeline's child session.
const PIPELINE_SOURCE: &str = "pipeline";

/// The store-backed [`ApprovalGate`]: pauses an `approval.required` step under a fresh
/// token until it is approved.
pub struct ApprovalManager {
    store: ExecutionStore,
    events: Option<Arc<dyn PipelineEvents>>,
    delivery: Option<Arc<dyn CompletionDelivery>>,
}

/// Names which collaborators are set; never prints a value.
impl fmt::Debug for ApprovalManager {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApprovalManager")
            .field("events", &self.events.is_some())
            .field("delivery", &self.delivery.is_some())
            .finish_non_exhaustive()
    }
}

impl ApprovalManager {
    /// A gate over `store` with no event callback and no webhook delivery.
    pub fn new(store: ExecutionStore) -> Self {
        Self {
            store,
            events: None,
            delivery: None,
        }
    }

    pub fn with_events(mut self, events: Arc<dyn PipelineEvents>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_delivery(mut self, delivery: Arc<dyn CompletionDelivery>) -> Self {
        self.delivery = Some(delivery);
        self
    }
}

/// `check_approval_gate` (`gatekeeper.py:75-165`). The timeout and the token are settled
/// before the first write, so a refused gate leaves no token behind. Both rows are written
/// before the webhook and the event, and neither of those can undo the pause.
impl ApprovalGate for ApprovalManager {
    fn check<'a>(
        &'a self,
        step: &'a Value,
        execution: &'a PipelineExecution,
        step_execution: &'a StepExecution,
        pipeline: &'a Value,
    ) -> BoxFuture<'a, Result<(), ExecError>> {
        Box::pin(async move {
            let Some(approval) = step
                .get("approval")
                .filter(|approval| approval.get("required").is_some_and(truthy))
            else {
                return Ok(());
            };
            // An approval resets the step and stamps `approved_at`, which passes the gate
            // once the run resumes. `approved_by` can be NULL on an approved row.
            if step_execution.approved_at.is_some() {
                return Ok(());
            }
            let timeout = timeout_seconds(approval)?;
            let token = new_token()?;
            let step_id = step.get("id").map_or_else(String::new, python_str);
            let message = approval
                .get("message")
                .filter(|message| truthy(message))
                .map_or_else(
                    || format!("Approval required for step '{step_id}'"),
                    python_str,
                );
            let update = StepUpdate {
                status: Some(StepStatus::WaitingApproval),
                approval_token: Some(&token),
                approval_timeout_seconds: timeout,
                ..StepUpdate::default()
            };
            let store = self.store.for_project(Some(execution.project_id));
            store
                .update_step_execution(step_execution.id, update)
                .await?;
            store
                .update_execution_status(
                    execution.id,
                    ExecutionStatus::WaitingApproval,
                    Some(&token),
                    None,
                )
                .await?;
            store.check_run_lease()?;
            if let Some(delivery) = &self.delivery {
                delivery
                    .webhook_approval_pending(execution, pipeline, &step_id, &token, &message)
                    .await;
            }
            store.check_run_lease()?;
            if let Some(events) = &self.events {
                let payload = fields([
                    ("step_id", Value::String(step_id.clone())),
                    ("step_name", Value::String(step_id.clone())),
                    ("message", Value::String(message.clone())),
                    ("token", Value::String(token.clone())),
                ]);
                let _ = events
                    .emit("approval_required", execution.id, payload)
                    .await;
            }
            Err(ExecError::ApprovalRequired(ApprovalRequired {
                execution_id: execution.id,
                step_id,
                token,
                message,
            }))
        })
    }
}

/// Approve the waiting step holding `token`: reset it to PENDING, record the decider and
/// return its execution, which is still waiting. The token works once.
pub async fn approve_step(
    store: &ExecutionStore,
    token: &str,
    approved_by: Option<&str>,
) -> Result<PipelineExecution, ExecError> {
    Ok(approve_with_launcher(store, token, approved_by).await?.0)
}

pub(super) async fn approve_with_launcher(
    store: &ExecutionStore,
    token: &str,
    approved_by: Option<&str>,
) -> Result<(PipelineExecution, Option<LauncherScope>), ExecError> {
    let (step, launcher) = store
        .decide_step_approval(token, StepStatus::Pending, approved_by, None)
        .await?
        .ok_or_else(|| token_refused(token))?;
    let execution = store
        .get_execution(step.execution_id)
        .await?
        .ok_or_else(|| execution_missing(step.execution_id))?;
    Ok((execution, launcher))
}

/// Reject the waiting step holding `token`: fail it, cancel its execution and close the
/// execution's live child session. The token works once.
///
/// An execution that is already terminal is refused as not found; its step stays failed.
pub async fn reject_step(
    store: &ExecutionStore,
    sessions: Option<&dyn PipelineSessions>,
    token: &str,
    rejected_by: Option<&str>,
) -> Result<PipelineExecution, ExecError> {
    let error = match rejected_by.filter(|decider| !decider.is_empty()) {
        Some(decider) => format!("Rejected by {decider}"),
        None => "Rejected".to_owned(),
    };
    let step = store
        .consume_step_approval(token, StepStatus::Failed, None, Some(&error))
        .await?
        .ok_or_else(|| token_refused(token))?;
    let execution = store
        .update_execution_status(step.execution_id, ExecutionStatus::Cancelled, None, None)
        .await?
        .ok_or_else(|| execution_missing(step.execution_id))?;
    close_child_session(sessions, &execution).await;
    Ok(execution)
}

/// What one expiry pass did. It holds ids and storage errors, never a token.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExpiryPass {
    /// `(step_id, execution_id)` of each expired step, in the order they expired.
    pub expired: Vec<(String, Uuid)>,
    /// The step row id and error of each step that could not be expired.
    pub failed: Vec<(i32, DomainError)>,
}

/// Expire up to `limit` overdue approvals in the store's scope, oldest first, closing each
/// cancelled execution's live child session. One failure does not end the pass; a failed
/// listing is returned.
pub async fn expire_approval_timeouts(
    store: &ExecutionStore,
    sessions: Option<&dyn PipelineSessions>,
    limit: i64,
) -> Result<ExpiryPass, DomainError> {
    let mut pass = ExpiryPass::default();
    for step in store.get_expired_approval_steps(limit).await? {
        if let Err(error) = store
            .expire_approval_timeout(step.id, step.execution_id)
            .await
        {
            pass.failed.push((step.id, error));
            continue;
        }
        // The expiry has committed, so an unreadable row only leaves the session open.
        if let Ok(Some(execution)) = store.get_execution(step.execution_id).await {
            close_child_session(sessions, &execution).await;
        }
        pass.expired.push((step.step_id, step.execution_id));
    }
    Ok(pass)
}

/// Close the live child session of a rejected or expired run, best effort
/// (`storage/pipelines.py:42-56`).
///
/// The lookup matches an external id in any project, which does not prove that the session
/// belongs to the run. So only the session named by `execution`, the stored row, is closed;
/// another session, a row without one, and a failed lookup or close change nothing.
async fn close_child_session(
    sessions: Option<&dyn PipelineSessions>,
    execution: &PipelineExecution,
) {
    let Some(sessions) = sessions else { return };
    let external_id = format!("pipeline-{}", execution.id);
    if let Ok(Some(live)) = sessions
        .find_active_by_external_id(&external_id, PIPELINE_SOURCE)
        .await
        && execution.session_id == Some(live.id)
    {
        let _ = sessions.close(live.id).await;
    }
}

/// `secrets.token_urlsafe(24)`: 24 bytes from the operating system's generator as 32
/// unpadded base64url characters. A generator failure is an error, never a weaker token.
fn new_token() -> Result<String, ExecError> {
    let mut bytes = [0_u8; TOKEN_BYTES];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| ExecError::Host("Could not generate an approval token".to_owned()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// The approval timeout as its `integer` column stores it; 0 and negative values are legal.
fn timeout_seconds(approval: &Value) -> Result<Option<i32>, ExecError> {
    match approval.get("timeout_seconds") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .and_then(|seconds| i32::try_from(seconds).ok())
            .map(Some)
            .ok_or_else(|| {
                ExecError::Invalid("approval.timeout_seconds must be a 32-bit integer".to_owned())
            }),
    }
}

pub(crate) fn token_refused(token: &str) -> ExecError {
    ExecError::Invalid(format!("Invalid or already used approval token: {token}"))
}

pub(crate) fn execution_missing(execution_id: Uuid) -> ExecError {
    ExecError::Invalid(format!("Execution {execution_id} not found"))
}
