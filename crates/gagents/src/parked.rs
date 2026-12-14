//! Whether a session is parked on a completion it subscribed to.

use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

/// The condition on an `agent_runs AS run` row that its run can still end.
///
/// A run that a daemon stop cancelled still counts until a successor consumes it or its reap is
/// requested, as in `src/gobby/storage/pipeline_subscribers.py:90-128`.
pub(crate) const CAN_STILL_END: &str = "(
    run.status IN ('queued', 'pending', 'running')
    OR (
        run.status = 'cancelled'
        AND run.terminal_reason IS NOT DISTINCT FROM 'daemon_stop'
        AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_resume_consumed_at', '') = ''
        AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_orphan_reap_requested_at', '') = ''
        AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_orphan_reap_started_at', '') = ''
        AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_orphan_reaped_at', '') = ''
    )
)";

/// Whether the session holds a durable subscription to an agent run that can still end.
///
/// # Errors
///
/// The read failed. Python's callers then treat the session as not parked
/// (`src/gobby/workflows/engine/core.py:369-380`).
pub async fn has_active_agent_wait(
    pool: &Pool,
    session_id: Uuid,
) -> Result<bool, TransactionError> {
    pool.read_snapshot(async |tx| {
        let row = tx
            .query_one(
                &format!(
                    "SELECT EXISTS (
                         SELECT 1
                         FROM completion_subscribers AS subscribers
                         JOIN agent_runs AS run ON run.id = subscribers.completion_id
                         WHERE subscribers.session_id = $1 AND {CAN_STILL_END}
                     )"
                ),
                &[&session_id],
            )
            .await?;
        Ok(row.get(0))
    })
    .await
}
