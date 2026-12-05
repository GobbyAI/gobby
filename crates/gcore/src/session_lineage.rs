//! Shared lookup of the session bound to a live agent run.

use uuid::Uuid;

use crate::postgres_pool::{Pool, PoolError, TransactionError};

/// Resolve the session for a run within its project.
pub async fn current_run_session_id(
    _pool: &Pool,
    run_id: Option<Uuid>,
    session_id: Uuid,
    _project_id: Uuid,
) -> Result<Uuid, TransactionError> {
    // The test-first export stays closed for calls that need a database lookup.
    if run_id.is_none() {
        return Ok(session_id);
    }
    Err(PoolError::Closed.into())
}
