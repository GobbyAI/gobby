//! The orphans of a daemon stop: parked runs that nothing resumed in time, or whose reap was
//! requested. This module selects them and stores each step of their reap. The daemon hands the
//! run off and releases what it held between [`claim`] and [`finish`].
//!
//! Ports the reap half of `src/gobby/storage/agent_resume.py` and the listing in
//! `src/gobby/storage/agents/_queries.py`.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::{RunSessionSnapshot, StatusSink, expire_run_session_in};
use serde_json::json;
use uuid::Uuid;

use super::{
    CONSUMED_AT, REAP_REQUESTED_AT, REAP_STARTED_AT, RelaunchError, ResumeKey, lock_run,
    lock_session, merge, metadata_sql,
};
use crate::run_liveness::isoformat;
use crate::spawn_resume_plan::truthy;

const REAPED_AT: &str = "daemon_stop_orphan_reaped_at";

/// A parked run whose recovery window is over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Orphan {
    pub run: Uuid,
    pub child_session: Uuid,
    /// The run's stored error, which names a refused relaunch.
    pub error: Option<String>,
}

/// The parked runs of `machine` that ended longer than `max_age` ago or whose reap was
/// requested, oldest first and at most `limit`. A run that was resumed or reaped, or whose
/// session another run owns, is not one.
pub async fn orphans(
    pool: &Pool,
    machine: Uuid,
    max_age: Duration,
    limit: i64,
) -> Result<Vec<Orphan>, RelaunchError> {
    let metadata = metadata_sql();
    let sql = format!(
        "SELECT id, child_session_id, error FROM agent_runs
         WHERE machine_id = $1 AND status = 'cancelled' AND terminal_reason = 'daemon_stop'
           AND COALESCE({metadata} ->> '{CONSUMED_AT}', '') = ''
           AND COALESCE({metadata} ->> '{REAPED_AT}', '') = ''
           AND EXISTS (SELECT 1 FROM sessions s
                       WHERE s.id = agent_runs.child_session_id
                         AND s.agent_run_id = agent_runs.id)
           AND (COALESCE(completed_at, updated_at, created_at)
                    < now() - make_interval(secs => $2)
                OR COALESCE({metadata} ->> '{REAP_REQUESTED_AT}', '') <> '')
         ORDER BY completed_at ASC NULLS FIRST, updated_at ASC
         LIMIT $3"
    );
    pool.read_snapshot(async |tx| {
        let rows = tx
            .query(&sql, &[&machine, &max_age.as_secs_f64(), &limit])
            .await?;
        Ok(rows
            .iter()
            .map(|row| Orphan {
                run: row.get(0),
                child_session: row.get(1),
                error: row.get(2),
            })
            .collect())
    })
    .await
}

/// Ask for the reap of a parked run before its window is over. `false` when the run is not
/// parked, was resumed or was reaped; nothing is written then.
pub async fn request(pool: &Pool, run: Uuid) -> Result<bool, RelaunchError> {
    pool.fenced_transaction(Some(&ResumeKey(run)), async |tx| {
        let Some(row) = lock_run(tx, run).await? else {
            return Ok(false);
        };
        if !row.parked() {
            return Ok(false);
        }
        let metadata = row.metadata()?;
        if [CONSUMED_AT, REAPED_AT]
            .iter()
            .any(|key| metadata.get(*key).is_some_and(truthy))
        {
            return Ok(false);
        }
        merge(tx, run, &json!({REAP_REQUESTED_AT: isoformat(Utc::now())})).await?;
        Ok(true)
    })
    .await
}

/// Fence a parked run against a relaunch before its resources are released. A second claim
/// keeps the first start, so an interrupted reap can go on. `false` when the run is not parked,
/// was resumed or reaped, or no longer owns `child_session`.
pub async fn claim(pool: &Pool, run: Uuid, child_session: Uuid) -> Result<bool, RelaunchError> {
    pool.fenced_transaction(Some(&ResumeKey(run)), async |tx| {
        let Some(row) = lock_run(tx, run).await? else {
            return Ok(false);
        };
        let owned = lock_session(tx, child_session)
            .await?
            .is_some_and(|session| session.run == Some(run));
        if !row.parked() || row.child_session != Some(child_session) || !owned {
            return Ok(false);
        }
        let metadata = row.metadata()?;
        let set = |key: &str| metadata.get(key).is_some_and(truthy);
        if set(CONSUMED_AT) || set(REAPED_AT) {
            return Ok(false);
        }
        if !set(REAP_STARTED_AT) {
            merge(tx, run, &json!({REAP_STARTED_AT: isoformat(Utc::now())})).await?;
        }
        Ok(true)
    })
    .await
}

/// End a claimed reap: expire the session if the run still owns it, and mark the run as reaped
/// last.
pub async fn finish(
    pool: &Pool,
    run: Uuid,
    child_session: Uuid,
    sessions: &StatusSink,
) -> Result<(), RelaunchError> {
    pool.fenced_transaction(Some(&ResumeKey(run)), async |tx| {
        let Some(row) = lock_run(tx, run).await? else {
            return Err(RelaunchError::RunMissing(run));
        };
        row.metadata()?;
        let owned = tx
            .query_opt(
                "SELECT status, updated_at FROM sessions
                 WHERE id = $1 AND agent_run_id = $2 AND status IS NOT NULL FOR UPDATE",
                &[&child_session, &run],
            )
            .await?;
        if let Some(session) = owned {
            let session = RunSessionSnapshot {
                id: child_session,
                status: session.get(0),
                updated_at: session.get(1),
            };
            expire_run_session_in(tx, run, &session, Arc::clone(sessions)).await?;
        }
        merge(tx, run, &json!({REAPED_AT: isoformat(Utc::now())})).await?;
        Ok(())
    })
    .await
}
