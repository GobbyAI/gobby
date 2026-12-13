//! The stored state the step tool check is judged on, read in the caller's transaction.

use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use super::driver::DriverError;
use super::step_tools::{ActiveStep, BoundTask};

/// The step the session's enabled instance is on (`enforcement_checks.py:360-376`). `None` when
/// the session has no enabled instance, or its instance is on no step.
pub async fn active_step(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<ActiveStep>, DriverError> {
    let _ = (txn, session_id);
    Err(DriverError::SeamUnavailable)
}

/// The task of the newest queued, pending or running agent run that names the session as its
/// child (`src/gobby/storage/agents/_queries.py:529-537`).
pub async fn bound_task(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<BoundTask>, DriverError> {
    let _ = (txn, session_id);
    Err(DriverError::SeamUnavailable)
}
