//! Task dispatch mutex owner operations.

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::WriteError;

/// Delete every dispatch mutex lease held by `run_id` and return how many were deleted.
pub async fn clear_dispatch_mutex_by_run(pool: &Pool, run_id: Uuid) -> Result<u64, WriteError> {
    let _ = (pool, run_id);
    Err(WriteError::Invalid(
        "clear_dispatch_mutex_by_run is not implemented".into(),
    ))
}
