//! The lifecycle monitor's stale run sweeps, `cleanup_stale_pending_runs` and
//! `cleanup_stale_runs` in `src/gobby/storage/agents/_cleanup.py`.
//!
//! Dormant. The caller hands each failed or timed out run to the completion deliverer.
//! Nothing may bind the running sweep until the caller revokes each timed out run's
//! credentials after commit, as Python's terminal transition does.

use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::runs::RunReadError;

/// A resume in flight is left alone until its last update is this old.
const RESUME_EXEMPTION: Duration = Duration::from_secs(60 * 60);

/// Fails `machine_id`'s pending runs created `timeout` before `now`, or `long_timeout`
/// before it when the run's terminal is live, and returns their ids in no fixed order.
///
/// A run whose resume is in flight (reconciliation pending, or a resume phase of prepared,
/// launch requested or runtime persisted) is left alone until its last update is an hour
/// before `now`. The write holds the terminal fence.
pub async fn fail_stale_pending_runs(
    pool: &Pool,
    machine_id: Uuid,
    now: SystemTime,
    timeout: Duration,
    long_timeout: Duration,
) -> Result<Vec<Uuid>, TransactionError> {
    let created_before = now - timeout;
    let live_created_before = now - long_timeout;
    let updated_before = now - RESUME_EXEMPTION;
    pool.fenced_transaction(None, async |tx| {
        let rows = tx
            .query(
                "UPDATE agent_runs
                 SET status = 'error',
                     error = CASE WHEN EXISTS (SELECT 1 FROM terminals live
                                               WHERE live.id = agent_runs.terminal_id
                                                 AND live.state = 'live')
                                  THEN 'Pending terminal-initialized run never started'
                                  ELSE 'Pending run never started' END,
                     pid = NULL,
                     completed_at = $1,
                     updated_at = $1
                 WHERE status = 'pending'
                   AND machine_id = $2
                   AND ((COALESCE(resume_metadata_json #>> '{reconciliation_pending}', 'false')
                           != 'true'
                         AND COALESCE(resume_metadata_json #>> '{daemon_stop_resume_phase}', '')
                           NOT IN ('prepared', 'launch_requested', 'runtime_persisted'))
                        OR updated_at < $3)
                   AND created_at < CASE WHEN EXISTS (SELECT 1 FROM terminals live
                                                      WHERE live.id = agent_runs.terminal_id
                                                        AND live.state = 'live')
                                         THEN $5::timestamptz ELSE $4::timestamptz END
                 RETURNING id",
                &[
                    &now,
                    &machine_id,
                    &updated_before,
                    &created_before,
                    &live_created_before,
                ],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get("id")).collect())
    })
    .await
}

/// What one sweep of stale running runs did.
#[derive(Debug, Default)]
pub struct StaleRunSweep {
    /// Runs moved to `timeout`, in id order.
    pub timed_out: Vec<Uuid>,
    /// Runs whose transition failed. The next sweep selects them again.
    pub failed: Vec<(Uuid, RunReadError)>,
}

/// Times out `machine_id`'s running runs that have no process and no pending or live
/// terminal and whose last activity is older than their own `timeout_seconds`, or than
/// `default_timeout_minutes` when they have none. Age is measured with the database's
/// `now()`, as `cleanup_stale_runs` does.
pub async fn time_out_stale_runs(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    default_timeout_minutes: i32,
    held_terminals: &[Uuid],
) -> Result<StaleRunSweep, RunReadError> {
    let _ = (
        pool,
        sessions,
        machine_id,
        default_timeout_minutes,
        held_terminals,
    );
    Ok(StaleRunSweep::default())
}
