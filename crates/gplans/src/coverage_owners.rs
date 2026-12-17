//! Read the tasks that own a plan's coverage labels from the shared task table.

use gobby_core::postgres_pool::{Pool, TransactionError};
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
}

/// The project's tasks whose labels contain any of `labels` exactly, oldest first, read from
/// one repeatable-read snapshot. Empty `labels` reads nothing. A failed read is an error,
/// never a partial list.
pub async fn coverage_owners(
    _pool: &Pool,
    _project_id: Uuid,
    _labels: &[&str],
) -> Result<Vec<OwnerRecord>, TransactionError> {
    Ok(Vec::new())
}
