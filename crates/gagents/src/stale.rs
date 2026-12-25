//! The lifecycle monitor's stale run sweeps, `cleanup_stale_pending_runs` and
//! `cleanup_stale_runs` in `src/gobby/storage/agents/_cleanup.py`.
//!
//! Dormant. Nothing may bind either sweep until the caller hands each failed or timed out run
//! to the daemon's completion deliverer after commit, which also revokes the run's
//! credentials. Python revokes a timed out run's in its terminal transition; its cleanup of
//! pending runs revokes nothing, so revoking a failed pending run's is a named difference.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::get_for_update;
use uuid::Uuid;

use crate::runs::{RunReadError, RunStatus};
use crate::termination::{RunEnding, store_ending};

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
/// `now()`, as `cleanup_stale_runs` does. Each run times out in its own transaction, and
/// only if it still qualifies once it and its terminal are locked.
pub async fn time_out_stale_runs(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    default_timeout_minutes: i32,
    held_terminals: &[Uuid],
) -> Result<StaleRunSweep, RunReadError> {
    let candidates = pool
        .fenced_transaction(None, async |tx| {
            stale_runs(tx, machine_id, default_timeout_minutes, None).await
        })
        .await?;
    let mut sweep = StaleRunSweep::default();
    for candidate in candidates {
        let sessions = Arc::clone(&sessions);
        let transitioned = pool
            .fenced_transaction(None, async |tx| {
                time_out(
                    tx,
                    sessions,
                    machine_id,
                    default_timeout_minutes,
                    candidate.id,
                    held_terminals,
                )
                .await
            })
            .await;
        match transitioned {
            Ok(true) => sweep.timed_out.push(candidate.id),
            Ok(false) => {}
            Err(error) => sweep.failed.push((candidate.id, error)),
        }
    }
    Ok(sweep)
}

/// A stale run, with what its transition stores.
struct StaleRun {
    id: Uuid,
    error: String,
    counters: [i32; 2],
}

/// `machine_id`'s stale running runs in id order, as `cleanup_stale_runs` selects them, or
/// only the run `only` when it still qualifies.
async fn stale_runs(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    default_timeout_minutes: i32,
    only: Option<Uuid>,
) -> Result<Vec<StaleRun>, TransactionError> {
    let resume_exemption_minutes = RESUME_EXEMPTION.as_secs_f64() / 60.0;
    let rows = tx
        .query(
            "WITH run_activity AS (
                 SELECT ar.id, ar.timeout_seconds, ar.pid, ar.terminal_id,
                        COALESCE(child.updated_at, ar.updated_at, ar.started_at)
                            AS last_activity_at,
                        COALESCE(child.tool_call_count, parent.tool_call_count,
                                 ar.tool_calls_count, 0) AS tool_calls_count,
                        COALESCE(child.turn_count, parent.turn_count, ar.turns_used, 0)
                            AS turns_used
                 FROM agent_runs ar
                 LEFT JOIN sessions child ON child.id = ar.child_session_id
                 LEFT JOIN sessions parent ON parent.id = ar.parent_session_id
                 WHERE ar.status = 'running' AND ar.machine_id = $1
                   AND ($4::uuid IS NULL OR ar.id = $4)
                   AND ((COALESCE(ar.resume_metadata_json #>> '{reconciliation_pending}',
                                  'false') != 'true'
                         AND COALESCE(ar.resume_metadata_json
                                      #>> '{daemon_stop_resume_phase}', '')
                             NOT IN ('prepared', 'launch_requested', 'runtime_persisted'))
                        OR ar.updated_at
                           < now() - ($2::double precision * interval '1 minute'))
             )
             SELECT id, timeout_seconds, tool_calls_count, turns_used
             FROM run_activity
             WHERE pid IS NULL
               AND NOT EXISTS (SELECT 1 FROM terminals t
                               WHERE t.id = run_activity.terminal_id
                                 AND t.state IN ('pending', 'live'))
               AND ((timeout_seconds IS NOT NULL
                     AND EXTRACT(EPOCH FROM (now() - last_activity_at)) > timeout_seconds)
                    OR (timeout_seconds IS NULL
                        AND last_activity_at < now() - ($3::int * interval '1 minute')))
             ORDER BY id",
            &[
                &machine_id,
                &resume_exemption_minutes,
                &default_timeout_minutes,
                &only,
            ],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let timeout_seconds: Option<f32> = row.get(1);
            StaleRun {
                id: row.get(0),
                // Python's int() truncates toward zero, as the cast does.
                error: timeout_seconds.map_or_else(
                    || format!("Exceeded default timeout ({default_timeout_minutes}m)"),
                    |seconds| format!("Exceeded timeout ({}s)", seconds as i64),
                ),
                counters: [row.get(2), row.get(3)],
            }
        })
        .collect())
}

/// Times out `run_id` if it is still stale once it and its terminal are locked. The
/// selection is read again under the locks, so a run that settled, resumed, became active
/// or gained a live terminal since it was selected is left alone, and the stored counts
/// are the current ones.
async fn time_out(
    tx: &Transaction<'_>,
    sessions: StatusSink,
    machine_id: Uuid,
    default_timeout_minutes: i32,
    run_id: Uuid,
    held_terminals: &[Uuid],
) -> Result<bool, RunReadError> {
    // Python's timeout transition locks the run, then its terminal, then its sessions.
    let Some(row) = tx
        .query_opt(
            "SELECT terminal_id FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&run_id],
        )
        .await?
    else {
        return Ok(false);
    };
    let terminal_id: Option<Uuid> = row.get(0);
    if let Some(terminal_id) = terminal_id {
        get_for_update(tx, terminal_id).await?;
    }
    let current = stale_runs(tx, machine_id, default_timeout_minutes, Some(run_id)).await?;
    let Some(run) = current.first() else {
        return Ok(false);
    };
    let ending = RunEnding {
        run_id: run.id,
        terminal_id,
        status: RunStatus::Timeout,
        error: Some(&run.error),
        result: None,
        terminal_reason: None,
        counters: Some(run.counters),
        sandbox_violations: None,
        held_terminals,
        composed: None,
    };
    store_ending(tx, sessions, &ending).await?;
    Ok(true)
}
