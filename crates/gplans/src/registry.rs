//! Read the shared plan registry within the caller's database transaction.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{FromRow, RowError, Transaction, TransactionError};
use tokio_postgres::Row;
use uuid::Uuid;

/// Stored plan metadata. The plan text is held in the owning checkout.
#[derive(Debug, PartialEq, Eq)]
pub struct PlanRecord {
    pub id: Uuid,
    pub project_id: Uuid,
    pub plan_id: String,
    pub plan_path: String,
    pub plan_hash: Option<String>,
    pub plan_kind: String,
    pub state: String,
    pub root_task_ref: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
}

impl FromRow for PlanRecord {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        Ok(Self {
            id: row.try_get("id")?,
            project_id: row.try_get("project_id")?,
            plan_id: row.try_get("plan_id")?,
            plan_path: row.try_get("plan_path")?,
            plan_hash: row.try_get("plan_hash")?,
            plan_kind: row.try_get("plan_kind")?,
            state: row.try_get("state")?,
            root_task_ref: row.try_get("root_task_ref")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            archived_at: row.try_get("archived_at")?,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PlanReadError {
    #[error("plan ref must not be blank")]
    BlankRef,
    #[error(transparent)]
    Database(#[from] TransactionError),
}

/// Find the most recently updated row matching a plan ID or root task reference.
/// A project selector scopes the lookup when one is supplied.
pub async fn get_plan(
    tx: &Transaction<'_>,
    plan_id_or_ref: &str,
    project_id: Option<Uuid>,
) -> Result<Option<PlanRecord>, PlanReadError> {
    // Python str.strip also treats the four ASCII information separators as whitespace.
    let trimmed = plan_id_or_ref
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}'));
    if trimmed.is_empty() {
        return Err(PlanReadError::BlankRef);
    }
    let root_ref = trimmed.strip_prefix('#').unwrap_or(trimmed);
    Ok(tx
        .query_opt_as(
            "SELECT * FROM plans
             WHERE (plan_id = $1 OR ltrim(root_task_ref, '#') = $2)
               AND ($3::uuid IS NULL OR project_id = $3)
             ORDER BY updated_at DESC
             LIMIT 1",
            &[&plan_id_or_ref, &root_ref, &project_id],
        )
        .await?)
}

/// List matching rows newest first, then by plan ID for equal timestamps.
pub async fn list_plans(
    tx: &Transaction<'_>,
    state: Option<&str>,
    plan_kind: Option<&str>,
    project_id: Option<Uuid>,
) -> Result<Vec<PlanRecord>, TransactionError> {
    tx.query_as(
        "SELECT * FROM plans
         WHERE ($1::text IS NULL OR state = $1)
           AND ($2::text IS NULL OR plan_kind = $2)
           AND ($3::uuid IS NULL OR project_id = $3)
         ORDER BY updated_at DESC, plan_id ASC",
        &[&state, &plan_kind, &project_id],
    )
    .await
}
