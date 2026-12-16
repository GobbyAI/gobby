//! Session skill usage: writes in the caller's transaction, and the Sessions count read.

use uuid::Uuid;

use crate::domain_error::DomainError;
use crate::postgres_pool::{Pool, Transaction, TransactionError};

/// The number of distinct skills a session used, as Python counts them. With a project, a
/// session outside that project counts nothing.
pub async fn skills_used(
    pool: &Pool,
    session_id: Uuid,
    project_id: Option<Uuid>,
) -> Result<i64, DomainError> {
    pool.transaction(None, async |tx| {
        let row = tx
            .query_one(
                "SELECT COUNT(DISTINCT skill_name) FROM session_skills WHERE session_id = $1
                 AND ($2::uuid IS NULL OR EXISTS
                      (SELECT 1 FROM sessions WHERE id = $1 AND project_id = $2))",
                &[&session_id, &project_id],
            )
            .await?;
        row.try_get(0).map_err(TransactionError::from)
    })
    .await
    .map_err(DomainError::internal)
}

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
