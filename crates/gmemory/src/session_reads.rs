//! Memory-owned session reads.

use gobby_core::{domain_error::DomainError, postgres_pool::Pool};
use uuid::Uuid;

/// The session memory snippets displayed in summary context.
pub async fn summary_context(_pool: &Pool, _session_id: Uuid) -> String {
    String::new()
}

/// The number of memory rows that reference a session, including deleted rows.
pub async fn memories_created(
    _pool: &Pool,
    _session_id: Uuid,
    _project_id: Option<Uuid>,
) -> Result<i64, DomainError> {
    Ok(0)
}
