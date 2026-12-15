//! Session skill usage writes in the caller's transaction.

use uuid::Uuid;

use crate::postgres_pool::{Transaction, TransactionError};

/// Record new skill usage in first-seen order and return the number inserted.
pub async fn record_skills_used(
    txn: &Transaction<'_>,
    session_id: Uuid,
    names: &[String],
) -> Result<u64, TransactionError> {
    let mut inserted = 0;
    for name in names {
        inserted += txn
            .execute(
                "INSERT INTO session_skills (session_id, skill_name) VALUES ($1, $2)
                 ON CONFLICT (session_id, skill_name) DO NOTHING",
                &[&session_id, name],
            )
            .await?;
    }
    Ok(inserted)
}
