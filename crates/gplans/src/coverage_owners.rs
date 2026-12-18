//! Read the tasks that own a plan's coverage labels from the shared task table.

use gobby_core::postgres_pool::{FromRow, Pool, RowError, TransactionError};
use tokio_postgres::Row;
use uuid::Uuid;

/// One task of the project that carries at least one requested coverage label.
#[derive(Debug, PartialEq, Eq)]
pub struct OwnerRecord {
    pub task_id: Uuid,
    pub project_id: Uuid,
    pub labels: Vec<String>,
    pub is_epic: bool,
    pub is_closed: bool,
    pub closed_reason: Option<String>,
    /// The task's recorded commit IDs; a NULL column reads as none.
    pub commits: Vec<String>,
    pub seq_num: Option<i64>,
}

impl FromRow for OwnerRecord {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        Ok(Self {
            task_id: row.try_get("id")?,
            project_id: row.try_get("project_id")?,
            labels: row.try_get("labels")?,
            is_epic: row.try_get("is_epic")?,
            is_closed: row.try_get("is_closed")?,
            closed_reason: row.try_get("closed_reason")?,
            commits: row.try_get("commits")?,
            seq_num: row.try_get("seq_num")?,
        })
    }
}

/// The project's tasks whose labels contain any of `labels` exactly, oldest first, read from
/// one repeatable-read snapshot. Empty `labels` reads nothing. A failed read is an error,
/// never a partial list.
///
/// Python pages this read by 50 without a transaction, so a concurrent task write can skip
/// or repeat an owner. One statement in one snapshot returns that paged union whole, in the
/// order of Python's `list_tasks(sort_by="created_at")`.
pub async fn coverage_owners(
    pool: &Pool,
    project_id: Uuid,
    labels: &[&str],
) -> Result<Vec<OwnerRecord>, TransactionError> {
    if labels.is_empty() {
        return Ok(Vec::new());
    }
    pool.read_snapshot(async |tx| {
        tx.query_as(
            "SELECT id, project_id,
                    ARRAY(SELECT jsonb_array_elements_text(labels)) AS labels,
                    COALESCE(task_type = 'epic', FALSE) AS is_epic,
                    closed_at IS NOT NULL AS is_closed,
                    closed_reason,
                    ARRAY(SELECT jsonb_array_elements_text(commits)) AS commits,
                    seq_num::bigint AS seq_num
               FROM tasks
              WHERE project_id = $1 AND labels ?| $2::text[]
              ORDER BY created_at ASC, priority ASC, created_at DESC, id ASC",
            &[&project_id, &labels],
        )
        .await
    })
    .await
}
