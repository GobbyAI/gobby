//! Task dispatch mutex owner operations.

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::WriteError;

/// Delete every dispatch mutex lease held by `run_id` and return how many were deleted.
///
/// The caller supplies an already admitted run. The delete runs in its own fenced
/// transaction, so an unarmed or revoked pool refuses before any statement runs. Mirrors
/// Python `TaskDispatchMutexManager.clear_by_run_id`.
pub async fn clear_dispatch_mutex_by_run(pool: &Pool, run_id: Uuid) -> Result<u64, WriteError> {
    pool.fenced_transaction(None, async |tx| {
        tx.execute(
            "DELETE FROM task_dispatch_mutex WHERE run_id = $1",
            &[&run_id],
        )
        .await
        .map_err(WriteError::from)
    })
    .await
}
