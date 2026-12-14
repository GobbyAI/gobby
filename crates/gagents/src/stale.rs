//! The lifecycle monitor's stale pending sweep, `cleanup_stale_pending_runs` in
//! `src/gobby/storage/agents/_cleanup.py`.
//!
//! Dormant. The caller hands each failed run to the completion deliverer.

use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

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
    let _ = (pool, machine_id, now, timeout, long_timeout);
    Ok(Vec::new())
}
