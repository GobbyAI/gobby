//! Task dispatch mutex owner operations.

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::postgres_pool::{LockTarget, Pool, Transaction};
use uuid::Uuid;

use super::{WriteError, column};

/// Delete every dispatch mutex lease held by `run_id` and return how many were deleted.
///
/// The caller supplies an already admitted run. The delete runs in its own fenced
/// transaction, so an unarmed or revoked pool refuses before any statement runs. Mirrors
/// Python `TaskDispatchMutexManager.clear_by_run_id`.
pub async fn clear_dispatch_mutex_by_run(pool: &Pool, run_id: Uuid) -> Result<u64, WriteError> {
    pool.fenced_transaction(None, async |tx| {
        clear_dispatch_mutex_by_run_in(tx, run_id).await
    })
    .await
}

/// [`clear_dispatch_mutex_by_run`] in the caller's transaction.
pub async fn clear_dispatch_mutex_by_run_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<u64, WriteError> {
    tx.execute(
        "DELETE FROM task_dispatch_mutex WHERE run_id = $1",
        &[&run_id],
    )
    .await
    .map_err(WriteError::from)
}

/// Python's `DispatchMutexRow` (`storage/hub/protocol.py:173-177`): serializes the
/// read-then-upsert of one task's lease, under Python's key text
/// (`postgres_pool.py:875-876`), so a native acquire and Python's acquire, refresh and renew
/// exclude each other.
///
/// Python ranks it 300 and takes it alone in its own transaction. Native takes it inside a
/// spawn's transaction that already holds the session-variable lock (950), so it ranks above
/// that. Python never holds this key while waiting on another, so the two orders cannot
/// deadlock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchMutexRow {
    pub task_id: Uuid,
}

impl LockTarget for DispatchMutexRow {
    fn priority(&self) -> i32 {
        960
    }

    fn keys(&self) -> Vec<String> {
        vec![format!("dispatch_mutex:{}", self.task_id)]
    }
}

/// One spawn's request for a task's dispatch lease.
#[derive(Debug, Clone, Copy)]
pub struct DispatchLease<'a> {
    pub task_id: Uuid,
    /// Unique to the spawn attempt.
    pub holder: &'a str,
    pub action_kind: &'a str,
    /// The pending run the lease is bound to from its first write.
    pub run_id: Uuid,
    pub now: DateTime<Utc>,
    pub ttl: TimeDelta,
}

/// The task's lease is active and belongs to another holder or another run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchLeaseHeld;

/// Take `lease` in the caller's transaction, as Python's `acquire_mutex` does
/// (`storage/tasks/_dispatch_mutex.py:79-124`) with the run given up front.
///
/// An active lease (`lease_until` at or after `now`) refuses another holder, and refuses the
/// same holder when it is bound to another run. Otherwise the lease is written, or rewritten
/// for a renewal or an expired lease, bound to `lease.run_id`. `Ok(Err(DispatchLeaseHeld))`
/// writes nothing; the caller decides whether to roll back.
pub async fn acquire_dispatch_lease_in(
    tx: &Transaction<'_>,
    lease: &DispatchLease<'_>,
) -> Result<Result<(), DispatchLeaseHeld>, WriteError> {
    // Taken before the lease is read, so the read and the write below see no other acquire.
    tx.acquire_lock(&DispatchMutexRow {
        task_id: lease.task_id,
    })
    .await?;
    let existing = tx
        .query_opt(
            "SELECT lease_until, lease_holder, run_id FROM task_dispatch_mutex
             WHERE task_id = $1",
            &[&lease.task_id],
        )
        .await?;
    if let Some(row) = existing {
        let until: Option<DateTime<Utc>> = column(&row, 0)?;
        let holder: Option<String> = column(&row, 1)?;
        let run: Option<Uuid> = column(&row, 2)?;
        if until.is_some_and(|until| until >= lease.now)
            && (holder.as_deref() != Some(lease.holder)
                || run.is_some_and(|run| run != lease.run_id))
        {
            return Ok(Err(DispatchLeaseHeld));
        }
    }
    tx.execute(
        "INSERT INTO task_dispatch_mutex
            (task_id, lease_until, lease_holder, run_id, action_kind, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (task_id) DO UPDATE SET
            lease_until = excluded.lease_until,
            lease_holder = excluded.lease_holder,
            run_id = excluded.run_id,
            action_kind = excluded.action_kind,
            updated_at = excluded.updated_at",
        &[
            &lease.task_id,
            &(lease.now + lease.ttl),
            &lease.holder,
            &lease.run_id,
            &lease.action_kind,
            &lease.now,
        ],
    )
    .await?;
    Ok(Ok(()))
}
