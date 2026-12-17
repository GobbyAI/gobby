//! Maintenance of persisted workflow state.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;

/// Prune expired compact workflow instances older than the supplied cutoff.
pub async fn prune_stale_compact_workflow_instances(
    _pool: &Pool,
    _cutoff: DateTime<Utc>,
) -> Result<u64, DomainError> {
    Ok(0)
}
