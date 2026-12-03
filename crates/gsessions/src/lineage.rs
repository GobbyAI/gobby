//! Parent-session lineage.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

/// Follow a session's parents within the caller's transaction.
pub async fn is_ancestor(
    _tx: &Transaction<'_>,
    _ancestor_id: Uuid,
    _session_id: Uuid,
) -> Result<bool, TransactionError> {
    Ok(false)
}
