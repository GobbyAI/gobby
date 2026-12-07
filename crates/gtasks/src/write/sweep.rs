//! The stale claim sweep (src/gobby/storage/tasks/_automation.py:40-148): release each open,
//! unescalated claim whose owner session is no longer live and may not resume. The periodic
//! step that runs it stays on Python until its cut binds the native one.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;

use super::WriteError;

/// Release every stale claim as of `now` and return how many were released. Each release is
/// its own guarded transaction that clears only the task's claim: no session projection,
/// session link or lifecycle event changes, as in Python.
pub async fn sweep_stale_claims(pool: &Pool, now: DateTime<Utc>) -> Result<u64, WriteError> {
    let _ = (pool, now);
    Err(WriteError::NotImplemented("sweep_stale_claims"))
}
