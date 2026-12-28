use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_sessions::model::{McpSession, SessionRow, TaskRefs};
use gobby_sessions::mutate::{
    SessionDeleteOutcome, StatusSink, delete_session_for_lifecycle_in, update_status_in,
};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{AcpSession, DeleteOutcome, LifecycleError};

#[cfg(test)]
mod tests;

impl From<TransactionError> for LifecycleError {
    fn from(_: TransactionError) -> Self {
        Self::Internal
    }
}

pub(super) async fn delete(
    pool: &Pool,
    session_id: Uuid,
    machine: Uuid,
    expected: &AcpSession,
    sink: StatusSink,
) -> Result<DeleteOutcome, LifecycleError> {
    capture(pool)?
        .scope(pool.transaction_with_savepoints(None, async |transaction| {
            if !lock_target(transaction, session_id, machine, expected).await? {
                return Ok(DeleteOutcome::Missing);
            }
            match delete_session_for_lifecycle_in(transaction, session_id, sink.clone())
                .await
                .map_err(|_| LifecycleError::Internal)?
            {
                SessionDeleteOutcome::Deleted => Ok(DeleteOutcome::Deleted),
                SessionDeleteOutcome::Missing => Ok(DeleteOutcome::Missing),
                SessionDeleteOutcome::Referenced => {
                    // The status writer publishes only after the outer transaction commits.
                    let row = update_status_in(transaction, session_id, "expired", None, sink)
                        .await
                        .map_err(|_| LifecycleError::Internal)?
                        .ok_or(LifecycleError::Internal)?;
                    wire(&row).map(DeleteOutcome::Expired)
                }
            }
        }))
        .await
}

pub(super) async fn expire(
    pool: &Pool,
    session_id: Uuid,
    machine: Uuid,
    expected: &AcpSession,
    sink: StatusSink,
) -> Result<Option<SessionRow>, LifecycleError> {
    capture(pool)?
        .scope(pool.transaction(None, async |transaction| {
            if !lock_target(transaction, session_id, machine, expected).await? {
                return Ok(None);
            }
            update_status_in(transaction, session_id, "expired", None, sink)
                .await
                .map_err(|_| LifecycleError::Internal)
        }))
        .await
}

pub(super) fn capture(pool: &Pool) -> Result<FenceCapture, LifecycleError> {
    let capture = FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence());
    capture
        .is_armed_for(pool)
        .then_some(capture)
        .ok_or(LifecycleError::Internal)
}

async fn lock_target(
    transaction: &gobby_core::postgres_pool::Transaction<'_>,
    session_id: Uuid,
    machine: Uuid,
    expected: &AcpSession,
) -> Result<bool, LifecycleError> {
    // Match the status writer's order before requesting a row lock. Attachment
    // cleanup, when required by its owner, takes its fence after this row lock.
    transaction
        .acquire_lock(&SessionVariableMutation { session_id })
        .await?;
    let rows = session_rows(
        transaction,
        SessionSelector::SessionIds(&[session_id]),
        RowLock::ForUpdate,
    )
    .await?;
    let Some(row) = rows.first() else {
        return Ok(false);
    };
    if row.machine_id != machine
        || row.project_id.to_string() != expected.project_id
        || row.workspace_generation != expected.workspace_generation
        || row.workspace_path.as_deref().map(std::path::Path::new)
            != expected.workspace_path.as_deref()
        || row.external_id != expected.external_id
        || row.source != expected.source
        || row.session_type != expected.session_type
        || row.sandbox_enabled.unwrap_or(false) != expected.sandbox_enabled
        || row.sandbox_policy_hash != expected.sandbox_policy_hash
    {
        return Err(LifecycleError::WorkspaceIdentity(
            "session identity changed before mutation".into(),
        ));
    }
    Ok(true)
}

pub(super) fn wire(row: &SessionRow) -> Result<Map<String, Value>, LifecycleError> {
    match serde_json::to_value(McpSession::from_row(row, TaskRefs::default())) {
        Ok(Value::Object(wire)) => Ok(wire),
        _ => Err(LifecycleError::Internal),
    }
}
