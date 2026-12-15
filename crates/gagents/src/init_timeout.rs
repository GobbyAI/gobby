//! The lifecycle monitor's initialization timeout, `check_initialization_timeout` in
//! `src/gobby/agents/agent_health.py`.
//!
//! Dormant. This module selects the runs whose provider never initialized; the caller
//! owns every stop and every cleanup.

use std::time::Duration;

use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

/// How the caller can stop a run that never initialized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitExit {
    /// The run's bound terminal is pending or live.
    Terminal(Uuid),
    /// The run has a process and no pending or live terminal; `terminal` is the bound
    /// terminal, if any.
    Process { pid: i32, terminal: Option<Uuid> },
    /// The run has neither a process nor a pending or live terminal.
    Neither,
}

/// A run whose provider never initialized within the timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninitializedRun {
    pub id: Uuid,
    pub exit: InitExit,
    pub error: String,
}

/// Returns `machine_id`'s active runs started `init_timeout` or more ago whose child
/// session shows no sign of provider initialization, in start order.
pub async fn uninitialized_runs(
    _pool: &Pool,
    _machine_id: Uuid,
    _init_timeout: Duration,
) -> Result<Vec<UninitializedRun>, TransactionError> {
    Ok(Vec::new())
}
