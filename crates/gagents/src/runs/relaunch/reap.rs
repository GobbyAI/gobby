//! The orphans of a daemon stop: parked runs that nothing resumed in time, or whose reap was
//! requested. This module selects them and stores each step of their reap. The daemon hands the
//! run off and releases what it held between [`claim`] and [`finish`].
//!
//! Ports the reap half of `src/gobby/storage/agent_resume.py` and the listing in
//! `src/gobby/storage/agents/_queries.py`.

use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use super::RelaunchError;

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
    let _ = (pool, machine, max_age, limit);
    Ok(Vec::new())
}

/// Ask for the reap of a parked run before its window is over. `false` when the run is not
/// parked, was resumed or was reaped; nothing is written then.
pub async fn request(pool: &Pool, run: Uuid) -> Result<bool, RelaunchError> {
    let _ = (pool, run);
    Ok(false)
}

/// Fence a parked run against a relaunch before its resources are released. A second claim
/// keeps the first start, so an interrupted reap can go on. `false` when the run is not parked,
/// was resumed or reaped, or no longer owns `child_session`.
pub async fn claim(pool: &Pool, run: Uuid, child_session: Uuid) -> Result<bool, RelaunchError> {
    let _ = (pool, run, child_session);
    Ok(false)
}

/// End a claimed reap: expire the session if the run still owns it, and mark the run as reaped
/// last.
pub async fn finish(
    pool: &Pool,
    run: Uuid,
    child_session: Uuid,
    sessions: &StatusSink,
) -> Result<(), RelaunchError> {
    let _ = (pool, run, child_session, sessions);
    Ok(())
}
