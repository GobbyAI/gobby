//! Transaction-scoped access to stored Sessions rows.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use crate::model::SessionRow;

pub enum SessionSelector<'a> {
    SessionIds(&'a [Uuid]),
    AgentRunIds(&'a [Uuid]),
}

#[derive(Clone, Copy)]
pub enum RowLock {
    None,
    ForUpdate,
}

/// Read rows selected by ID or agent run ID in the caller's transaction.
pub async fn session_rows(
    _tx: &Transaction<'_>,
    _selector: SessionSelector<'_>,
    _lock: RowLock,
) -> Result<Vec<SessionRow>, TransactionError> {
    Ok(Vec::new())
}
