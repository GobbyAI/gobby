//! Durable transitions of a parked run's relaunch: refuse it, hand it to its successor, take a
//! prepared successor back, and count failed attempts.
//!
//! Ports the relaunch half of `src/gobby/storage/agent_resume.py`. Nothing here launches a
//! process, and no production caller is bound yet.
//!
//! Each transition is one fenced transaction. It locks in this order: the original's resume
//! key, the task row, the successor's run key, the original's row, the successor's row, the
//! session row, and last the task's dispatch key.

use std::fmt;

use chrono::Utc;
use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use gobby_tasks::write::WriteError;
use gobby_tasks::write::dispatch_mutex::{DispatchLease, acquire_dispatch_lease_in};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::RunReadError;
use super::restart::credentials;
use crate::remote_stop::{NORMALIZE_METADATA, run_workspace_held_in};
use crate::run_liveness::isoformat;
use crate::spawn_prepare::DISPATCH_LEASE_TTL;
use crate::spawn_resume_plan::truthy;

// Keys of `src/gobby/storage/daemon_resume_keys.py`.
const PHASE: &str = "daemon_stop_resume_phase";
const CONSUMED_AT: &str = "daemon_stop_resume_consumed_at";
const CONSUMED_BY: &str = "daemon_stop_resume_consumed_by_run_id";
const FAILURE_COUNT: &str = "daemon_stop_resume_failure_count";
const REAP_STARTED_AT: &str = "daemon_stop_orphan_reap_started_at";
const REAP_REQUESTED_AT: &str = "daemon_stop_orphan_reap_requested_at";
const FINALIZED_AT: &str = "daemon_stop_resume_finalized_at";
const RESUMED_FROM: &str = "resumed_from_run_id";
const PRE_BIND_SESSION_STATUS: &str = "daemon_stop_resume_pre_bind_session_status";
const DISPATCH_LEASE_HELD: &str = "daemon_stop_dispatch_lease_held";
const SPAWN_LEASE_RUN: &str = "spawn_lease_run_id";

/// A parked run, the run that resumes it, and the session both share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Relaunch {
    pub original: Uuid,
    pub successor: Uuid,
    pub child_session: Uuid,
}

/// The committed hand-off of a parked run to its successor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finalized {
    /// Sessions waiting on the successor, ordered by id.
    pub subscribers: Vec<Uuid>,
    /// An earlier call committed the hand-off; this one wrote nothing.
    pub already_finalized: bool,
}

/// What a rollback did. Only [`Rollback::RolledBack`] writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rollback {
    RolledBack,
    /// The successor is gone, was launched, resumes another run, or no longer owns the session.
    NotPrepared,
    /// The successor carries a remote stop that is still held.
    StopHeld,
    /// Managed executions of the successor whose credentials are not revoked. The caller
    /// revokes them and retries.
    CredentialsLeft(Vec<Uuid>),
}

/// Why a hand-off was refused, in the order the checks run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalizeRefusal {
    RunMissing,
    SessionMissing,
    NotParked,
    ForeignSuccessor,
    SessionNotOwned,
    SessionTerminal,
    Reaping,
    NotReferenced,
    Consumed,
    Phase,
}

impl fmt::Display for FinalizeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RunMissing => "Daemon resume finalization requires existing run rows",
            Self::SessionMissing => "Daemon resume finalization requires an existing session row",
            Self::NotParked => "Daemon resume original is not parked",
            Self::ForeignSuccessor => "Daemon resume successor belongs to another session",
            Self::SessionNotOwned => "Daemon resume successor does not own the durable session",
            Self::SessionTerminal => "Daemon resume cannot activate a terminal session",
            Self::Reaping => "Daemon resume original is owned by the orphan reaper",
            Self::NotReferenced => "Daemon resume successor does not reference the original run",
            Self::Consumed => "Daemon resume original was consumed by another successor",
            Self::Phase => "Daemon resume successor phase cannot finalize",
        })
    }
}

/// Why a transition failed. Nothing is written.
#[derive(Debug)]
pub enum RelaunchError {
    Read(RunReadError),
    /// The task's spawn lease could not be written.
    Lease(WriteError),
    Refused(FinalizeRefusal),
    RunMissing(Uuid),
}

impl fmt::Display for RelaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(f),
            Self::Lease(error) => error.fmt(f),
            Self::Refused(refusal) => refusal.fmt(f),
            Self::RunMissing(run) => write!(f, "Agent run {run} not found"),
        }
    }
}

impl std::error::Error for RelaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Lease(error) => Some(error),
            Self::Refused(_) | Self::RunMissing(_) => None,
        }
    }
}

impl From<TransactionError> for RelaunchError {
    fn from(error: TransactionError) -> Self {
        Self::Read(error.into())
    }
}

impl From<RunReadError> for RelaunchError {
    fn from(error: RunReadError) -> Self {
        Self::Read(error)
    }
}

/// The key Python's `_lock_resume_fence` takes for a parked run, so the two daemons never
/// change one hand-off at once. A transition takes it before every other lock.
struct ResumeKey(Uuid);

impl LockTarget for ResumeKey {
    fn priority(&self) -> i32 {
        500
    }

    fn keys(&self) -> Vec<String> {
        vec![format!("daemon-resume:{}", self.0)]
    }
}

/// Fence a parked run that cannot be relaunched, storing `error`. The run stays `daemon_stop`,
/// so the orphan reaper releases what it holds. `false` when the run is not parked, is consumed
/// or is already being reaped.
pub async fn refuse(
    pool: &Pool,
    original: Uuid,
    child_session: Uuid,
    error: &str,
) -> Result<bool, RelaunchError> {
    pool.fenced_transaction(Some(&ResumeKey(original)), async |tx| {
        let Some(run) = lock_run(tx, original).await? else {
            return Ok(false);
        };
        let owned = lock_session(tx, child_session)
            .await?
            .is_some_and(|session| session.run == Some(original));
        if !run.parked() || run.child_session != Some(child_session) || !owned {
            return Ok(false);
        }
        let metadata = run.metadata()?;
        if [CONSUMED_AT, REAP_STARTED_AT, REAP_REQUESTED_AT]
            .iter()
            .any(|key| metadata.get(*key).is_some_and(truthy))
        {
            return Ok(false);
        }
        merge(
            tx,
            original,
            &json!({REAP_REQUESTED_AT: isoformat(Utc::now())}),
        )
        .await?;
        tx.execute(
            "UPDATE agent_runs SET error = $2 WHERE id = $1",
            &[&original, &error],
        )
        .await?;
        Ok(true)
    })
    .await
}

/// Consume the original and move its waiters, session and spawn lease to the successor.
/// Repeating a committed hand-off answers it again, whatever happened to the session since.
pub async fn finalize(pool: &Pool, relaunch: Relaunch) -> Result<Finalized, RelaunchError> {
    let Relaunch {
        original,
        successor,
        child_session,
    } = relaunch;
    pool.fenced_transaction(Some(&ResumeKey(original)), async |tx| {
        // The lease insert below locks the task through its foreign key. Taking that lock here
        // keeps the task before the runs. Only a spawn sets a run's task, so a parked run keeps
        // the task read here until its row is locked, or loses it when the task is deleted.
        tx.query_opt(
            "SELECT 1 FROM tasks WHERE id = (SELECT task_id FROM agent_runs WHERE id = $1)
             FOR KEY SHARE",
            &[&original],
        )
        .await?;
        let parked = lock_run(tx, original).await?;
        let resumed = lock_run(tx, successor).await?;
        let session = lock_session(tx, child_session).await?;
        let refused = |refusal| Err(RelaunchError::Refused(refusal));
        let (Some(parked), Some(resumed)) = (parked, resumed) else {
            return refused(FinalizeRefusal::RunMissing);
        };
        let consumed = parked.metadata()?;
        let launched = resumed.metadata()?;
        let by_successor = names(consumed, CONSUMED_BY, successor);
        let phase = launched.get(PHASE).and_then(Value::as_str);
        if phase == Some("finalized") && by_successor {
            return Ok(Finalized {
                subscribers: subscribers(tx, successor).await?,
                already_finalized: true,
            });
        }

        let Some(session) = session else {
            return refused(FinalizeRefusal::SessionMissing);
        };
        if !parked.parked() {
            return refused(FinalizeRefusal::NotParked);
        }
        if resumed.child_session != Some(child_session) {
            return refused(FinalizeRefusal::ForeignSuccessor);
        }
        if session.run != Some(successor) {
            return refused(FinalizeRefusal::SessionNotOwned);
        }
        if session.terminal() {
            return refused(FinalizeRefusal::SessionTerminal);
        }
        if consumed.get(REAP_STARTED_AT).is_some_and(truthy) {
            return refused(FinalizeRefusal::Reaping);
        }
        if !names(launched, RESUMED_FROM, original) {
            return refused(FinalizeRefusal::NotReferenced);
        }
        // A consumption without its successor's id belongs to nobody we can name.
        if !by_successor
            && (consumed.contains_key(CONSUMED_AT)
                || consumed.get(CONSUMED_BY).is_some_and(|by| !by.is_null()))
        {
            return refused(FinalizeRefusal::Consumed);
        }
        if !matches!(
            phase,
            Some("launch_requested" | "runtime_persisted" | "finalized")
        ) {
            return refused(FinalizeRefusal::Phase);
        }

        let now = Utc::now();
        let first = |metadata: &Map<String, Value>, key: &str| {
            metadata
                .get(key)
                .filter(|at| truthy(at))
                .cloned()
                .unwrap_or_else(|| Value::String(isoformat(now)))
        };
        merge(
            tx,
            original,
            &json!({
                CONSUMED_AT: first(consumed, CONSUMED_AT),
                CONSUMED_BY: successor.to_string(),
            }),
        )
        .await?;
        merge(
            tx,
            successor,
            &json!({PHASE: "finalized", FINALIZED_AT: first(launched, FINALIZED_AT)}),
        )
        .await?;
        move_waiters(tx, original, successor).await?;
        tx.execute(
            "UPDATE sessions
             SET status = CASE WHEN status IN ('paused', 'waiting', 'idle') THEN 'active'
                               ELSE status END,
                 updated_at = statement_timestamp()
             WHERE id = $1",
            &[&child_session],
        )
        .await?;
        if let Some(task_id) = parked.task
            && consumed.get(DISPATCH_LEASE_HELD).is_some_and(truthy)
        {
            // A live rival keeps its lease. Python records the hand-off all the same, so restart
            // recovery can restore the successor's lease later.
            let _held = acquire_dispatch_lease_in(
                tx,
                &DispatchLease {
                    task_id,
                    holder: &format!("spawn-agent:resume:{successor}"),
                    action_kind: "spawn_agent",
                    run_id: successor,
                    now,
                    ttl: DISPATCH_LEASE_TTL,
                },
            )
            .await
            .map_err(RelaunchError::Lease)?;
            merge(
                tx,
                successor,
                &json!({SPAWN_LEASE_RUN: successor.to_string()}),
            )
            .await?;
        }
        Ok(Finalized {
            subscribers: subscribers(tx, successor).await?,
            already_finalized: false,
        })
    })
    .await
}

/// Give the session and waiters of a successor that never launched back to the original, and
/// delete the successor.
///
/// Python deletes a successor whose credentials still work or whose remote stop is still held,
/// and leaves its waiters behind. Here the first two keep the row and the waiters move back.
pub async fn rollback_prepared(pool: &Pool, relaunch: Relaunch) -> Result<Rollback, RelaunchError> {
    let Relaunch {
        original,
        successor,
        child_session,
    } = relaunch;
    let auth = credentials::schema(pool).await?;
    pool.fenced_transaction(Some(&ResumeKey(original)), async |tx| {
        // The credential issuers' key for a run (schema step 521).
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&successor.to_string()],
        )
        .await?;
        let parked = lock_run(tx, original).await?;
        let prepared = lock_run(tx, successor).await?;
        let session = lock_session(tx, child_session).await?;
        let (Some(_), Some(prepared), Some(session)) = (parked, prepared, session) else {
            return Ok(Rollback::NotPrepared);
        };
        let metadata = prepared.metadata()?;
        if prepared.status != "pending"
            || metadata.get(PHASE).and_then(Value::as_str) != Some("prepared")
            || !names(metadata, RESUMED_FROM, original)
            || session.run != Some(successor)
            || session.terminal()
        {
            return Ok(Rollback::NotPrepared);
        }
        if run_workspace_held_in(tx, successor).await? {
            return Ok(Rollback::StopHeld);
        }
        // A statement after the run key's, so it sees what the last issuer committed.
        let left: Vec<Uuid> = tx
            .query(
                &format!(
                    "SELECT DISTINCT managed_execution_id FROM {auth}.managed_binding_states($1)
                     WHERE agent_run_id = $2 ORDER BY 1"
                ),
                &[&prepared.machine, &successor],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        if !left.is_empty() {
            return Ok(Rollback::CredentialsLeft(left));
        }

        // Before the delete, whose foreign key would clear the session's run.
        tx.execute(
            "UPDATE sessions
             SET agent_run_id = $2, status = COALESCE($3, status),
                 updated_at = statement_timestamp()
             WHERE id = $1",
            &[
                &child_session,
                &original,
                &metadata
                    .get(PRE_BIND_SESSION_STATUS)
                    .and_then(Value::as_str),
            ],
        )
        .await?;
        move_waiters(tx, successor, original).await?;
        tx.execute("DELETE FROM agent_runs WHERE id = $1", &[&successor])
            .await?;
        Ok(Rollback::RolledBack)
    })
    .await
}

/// Count one more failed relaunch of `run` and answer the new count.
pub async fn count_failure(pool: &Pool, run: Uuid) -> Result<i32, RelaunchError> {
    pool.fenced_transaction(Some(&ResumeKey(run)), async |tx| {
        let Some(row) = lock_run(tx, run).await? else {
            return Err(RelaunchError::RunMissing(run));
        };
        let failures = match row.metadata()?.get(FAILURE_COUNT) {
            Some(Value::String(text)) => text.parse().ok(),
            Some(value) => value.as_i64().and_then(|count| i32::try_from(count).ok()),
            None => None,
        };
        let failures = failures
            .filter(|count: &i32| *count >= 0)
            .unwrap_or(0)
            .saturating_add(1);
        merge(tx, run, &json!({FAILURE_COUNT: failures})).await?;
        Ok(failures)
    })
    .await
}

/// The stored metadata as a SQL expression: older rows hold the object as JSON text, and a run
/// without metadata has an empty object.
fn metadata_sql() -> String {
    format!("COALESCE(NULLIF({NORMALIZE_METADATA}, 'null'::jsonb), '{{}}'::jsonb)")
}

/// A run row, locked until the transaction ends.
struct LockedRun {
    status: String,
    terminal_reason: Option<String>,
    child_session: Option<Uuid>,
    task: Option<Uuid>,
    machine: Uuid,
    metadata: Value,
}

impl LockedRun {
    fn parked(&self) -> bool {
        self.status == "cancelled" && self.terminal_reason.as_deref() == Some("daemon_stop")
    }

    /// Metadata that is no object may hide a remote stop, so no transition writes over it.
    fn metadata(&self) -> Result<&Map<String, Value>, RunReadError> {
        self.metadata.as_object().ok_or(RunReadError::Decode {
            column: "resume_metadata_json",
        })
    }
}

async fn lock_run(tx: &Transaction<'_>, run: Uuid) -> Result<Option<LockedRun>, TransactionError> {
    let sql = format!(
        "SELECT status, terminal_reason, child_session_id, task_id, machine_id, {}
         FROM agent_runs WHERE id = $1 FOR UPDATE",
        metadata_sql()
    );
    Ok(tx.query_opt(&sql, &[&run]).await?.map(|row| LockedRun {
        status: row.get(0),
        terminal_reason: row.get(1),
        child_session: row.get(2),
        task: row.get(3),
        machine: row.get(4),
        metadata: row.get(5),
    }))
}

/// A session row, locked until the transaction ends.
struct LockedSession {
    status: String,
    run: Option<Uuid>,
}

impl LockedSession {
    fn terminal(&self) -> bool {
        matches!(self.status.as_str(), "expired" | "deleted")
    }
}

async fn lock_session(
    tx: &Transaction<'_>,
    session: Uuid,
) -> Result<Option<LockedSession>, TransactionError> {
    Ok(tx
        .query_opt(
            "SELECT COALESCE(status, ''), agent_run_id FROM sessions WHERE id = $1 FOR UPDATE",
            &[&session],
        )
        .await?
        .map(|row| LockedSession {
            status: row.get(0),
            run: row.get(1),
        }))
}

/// Whether `metadata` stores `run`'s id under `key`.
fn names(metadata: &Map<String, Value>, key: &str, run: Uuid) -> bool {
    metadata.get(key).and_then(Value::as_str) == Some(run.to_string().as_str())
}

/// Set only `patch`'s keys in the metadata of a run whose row is locked and readable.
async fn merge(tx: &Transaction<'_>, run: Uuid, patch: &Value) -> Result<(), TransactionError> {
    let sql = format!(
        "UPDATE agent_runs
         SET resume_metadata_json = {} || $2::jsonb, updated_at = statement_timestamp()
         WHERE id = $1",
        metadata_sql()
    );
    tx.execute(&sql, &[&run, patch]).await?;
    Ok(())
}

/// Move every session waiting on `from` to `to`, once each.
async fn move_waiters(tx: &Transaction<'_>, from: Uuid, to: Uuid) -> Result<(), TransactionError> {
    tx.execute(
        "INSERT INTO completion_subscribers (completion_id, session_id)
         SELECT $2::uuid, session_id FROM completion_subscribers WHERE completion_id = $1
         ON CONFLICT (completion_id, session_id) DO NOTHING",
        &[&from, &to],
    )
    .await?;
    tx.execute(
        "DELETE FROM completion_subscribers WHERE completion_id = $1",
        &[&from],
    )
    .await?;
    Ok(())
}

async fn subscribers(tx: &Transaction<'_>, run: Uuid) -> Result<Vec<Uuid>, TransactionError> {
    Ok(tx
        .query(
            "SELECT session_id FROM completion_subscribers WHERE completion_id = $1
             ORDER BY session_id",
            &[&run],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}
