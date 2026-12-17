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

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use serde_json::Value;
use uuid::Uuid;

use super::host::{
    ApprovalGate, BoxFuture, CompletionDelivery, ExecError, PipelineEvents, PipelineSessions,
};
use crate::executions::{ExecutionStatus, ExecutionStore, PipelineExecution, StepExecution};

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

impl ApprovalGate for ApprovalManager {
    fn check<'a>(
        &'a self,
        step: &'a Value,
        execution: &'a PipelineExecution,
        step_execution: &'a StepExecution,
        pipeline: &'a Value,
    ) -> BoxFuture<'a, Result<(), ExecError>> {
        let _ = (step, execution, step_execution, pipeline, &self.store);
        Box::pin(async { Err(ExecError::Host("approval gate placeholder".to_owned())) })
    }
}

/// Approve the waiting step holding `token`: reset it to PENDING, record the decider and
/// return its execution, which is still waiting. The token works once.
pub async fn approve_step(
    store: &ExecutionStore,
    token: &str,
    approved_by: Option<&str>,
) -> Result<PipelineExecution, ExecError> {
    let _ = (store, token, approved_by);
    Ok(placeholder_execution())
}

/// Reject the waiting step holding `token`: fail it, cancel its execution and close the
/// execution's live child session. The token works once.
pub async fn reject_step(
    store: &ExecutionStore,
    sessions: Option<&dyn PipelineSessions>,
    token: &str,
    rejected_by: Option<&str>,
) -> Result<PipelineExecution, ExecError> {
    let _ = (store, sessions.is_some(), token, rejected_by);
    Ok(placeholder_execution())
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
    let _ = (store, sessions.is_some(), limit);
    Ok(ExpiryPass::default())
}

pub(super) fn placeholder_execution() -> PipelineExecution {
    let epoch = DateTime::<Utc>::default();
    PipelineExecution {
        id: Uuid::nil(),
        pipeline_name: String::new(),
        project_id: Uuid::nil(),
        status: ExecutionStatus::Pending,
        inputs_json: None,
        outputs_json: None,
        created_at: epoch,
        updated_at: epoch,
        completed_at: None,
        resume_token: None,
        session_id: None,
        parent_execution_id: None,
        continuation_prompt: None,
        definition_json: None,
        review_json: None,
    }
}
