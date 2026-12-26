//! Dormant expansion runtime API.

use std::sync::Arc;

use gobby_agents::{completion_wait::CompletionWaiter, messaging::Mailbox};
use gobby_core::postgres_pool::Pool;
use gobby_plans::expansion_runs::ExpansionRun;
use uuid::Uuid;

use crate::expansion_compile::ExpansionCompiler;

/// Arguments to start an expansion for a task.
pub struct StartExpansion {
    pub parent_task_id: Uuid,
    pub plan_file: Option<String>,
    pub auto_apply: bool,
    pub subscribe_caller: bool,
    pub force_new: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// Refusals at the expansion runtime boundary.
#[derive(Debug, thiserror::Error)]
pub enum ExpansionRuntimeError {
    #[error("Expansion task not found")]
    TaskNotFound,
    #[error("Expansion run not found")]
    RunNotFound,
    #[error("Expansion lease is unavailable")]
    LeaseUnavailable,
    #[error("Native expansion runtime is unavailable")]
    Unavailable,
}

/// Daemon-owned expansion execution and its completion delivery.
pub struct ExpansionRuntime;

impl ExpansionRuntime {
    pub fn new(
        _pool: Arc<Pool>,
        _compiler: ExpansionCompiler,
        _waiter: Arc<CompletionWaiter>,
        _mailbox: Arc<Mailbox>,
    ) -> Self {
        Self
    }

    pub async fn start(
        &self,
        _session_id: Uuid,
        _request: StartExpansion,
    ) -> Result<ExpansionRun, ExpansionRuntimeError> {
        Err(ExpansionRuntimeError::Unavailable)
    }

    pub async fn resume(
        &self,
        _session_id: Uuid,
        _run_id: Uuid,
    ) -> Result<ExpansionRun, ExpansionRuntimeError> {
        Err(ExpansionRuntimeError::Unavailable)
    }

    pub async fn cancel(
        &self,
        _session_id: Uuid,
        _run_id: Uuid,
    ) -> Result<ExpansionRun, ExpansionRuntimeError> {
        Err(ExpansionRuntimeError::Unavailable)
    }
}
