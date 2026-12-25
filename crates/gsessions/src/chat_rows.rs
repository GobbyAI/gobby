//! Stored web chat sessions. Only the chat owner can revive a session or extend its approvals.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use crate::model::SessionRow;
use crate::mutate::StatusSink;

pub async fn read(
    _tx: &Transaction<'_>,
    _session: Uuid,
    _project: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    Ok(None)
}

pub async fn approve(
    _tx: &Transaction<'_>,
    _session: Uuid,
    _project: Uuid,
    _key: &str,
) -> Result<bool, TransactionError> {
    Ok(false)
}

pub async fn activate(
    _tx: &Transaction<'_>,
    _session: Uuid,
    _project: Uuid,
    _sink: StatusSink,
) -> Result<bool, TransactionError> {
    Ok(false)
}
