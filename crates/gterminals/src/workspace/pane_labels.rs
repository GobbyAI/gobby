use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

/// Clears the bound pane's label in the caller's transaction and returns its ID on change.
pub async fn clear_pane_label(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
) -> Result<Option<Uuid>, TransactionError> {
    let row = tx
        .query_opt(
            "UPDATE workspace_panes SET label = NULL, updated_at = now()
             WHERE terminal_id = $1 AND label IS NOT NULL
             RETURNING id",
            &[&terminal_id],
        )
        .await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}
