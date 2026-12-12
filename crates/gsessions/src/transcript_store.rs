//! The transcript service's row reads and its one write.

use chrono::Utc;
use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

use crate::model::SessionRow;
use crate::store::session_row;

/// The row with exactly this id, as Python's `SessionManager.get` reads it.
pub(crate) async fn literal_row(
    pool: &Pool,
    id: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    pool.transaction(None, async |tx| session_row(tx, id).await)
        .await
}

/// Python's `reset_transcript_processed` after a restore, fenced to this machine's row: the
/// five processing fields and `updated_at`. False when no row of this machine matched.
pub(crate) async fn reset_processing(
    pool: &Pool,
    id: Uuid,
    machine_id: Uuid,
) -> Result<bool, TransactionError> {
    pool.transaction(None, async |tx| {
        let updated = tx
            .execute(
                "UPDATE sessions SET transcript_processed = FALSE,
                    transcript_processing_failure_count = 0,
                    transcript_processing_last_error_code = NULL,
                    transcript_processing_last_error = NULL,
                    transcript_processing_last_failed_at = NULL,
                    updated_at = $3
                WHERE id = $1 AND machine_id = $2",
                &[&id, &machine_id, &Utc::now()],
            )
            .await?;
        Ok(updated == 1)
    })
    .await
}
