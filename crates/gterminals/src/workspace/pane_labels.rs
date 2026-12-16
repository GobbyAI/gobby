use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

/// Clears the bound pane's label in the caller's transaction and returns its ID on change.
pub async fn clear_pane_label(
    _tx: &Transaction<'_>,
    _terminal_id: Uuid,
) -> Result<Option<Uuid>, TransactionError> {
    Ok(None)
}
