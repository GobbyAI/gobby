//! Maintenance of persisted workflow state.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;

/// Prune expired compact workflow instances older than the supplied cutoff.
///
/// With no cutoff, use the database clock and the 24-hour session revival horizon.
pub async fn prune_stale_compact_workflow_instances(
    pool: &Pool,
    cutoff: Option<DateTime<Utc>>,
) -> Result<u64, DomainError> {
    pool.transaction(None, async |txn| {
        txn.execute(
            "DELETE FROM agent_step_instances wi
             USING sessions s, session_variables sv
             WHERE wi.session_id = s.id
               AND sv.session_id = s.id
               AND s.status = 'expired'
               AND s.source <> 'system'
               AND sv.variables ? 'handoff_source'
               AND s.updated_at < COALESCE($1::timestamptz, NOW() - INTERVAL '24 hours')",
            &[&cutoff],
        )
        .await
    })
    .await
    .map_err(DomainError::internal)
}
