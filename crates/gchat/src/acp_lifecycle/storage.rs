use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::{SessionDeleteOutcome, StatusSink, delete_session_for_lifecycle_in};
use uuid::Uuid;

use super::{DeleteOutcome, LifecycleError};

#[cfg(test)]
mod tests;

async fn delete(
    pool: &Pool,
    session_id: Uuid,
    sink: StatusSink,
) -> Result<DeleteOutcome, LifecycleError> {
    let outcome: anyhow::Result<_> = pool
        .transaction_with_savepoints(None, async |transaction| {
            Ok(delete_session_for_lifecycle_in(transaction, session_id, sink).await?)
        })
        .await;
    match outcome.map_err(|_| LifecycleError::Internal)? {
        SessionDeleteOutcome::Deleted => Ok(DeleteOutcome::Deleted),
        SessionDeleteOutcome::Missing => Ok(DeleteOutcome::Missing),
        SessionDeleteOutcome::Referenced => Err(LifecycleError::Internal),
    }
}
