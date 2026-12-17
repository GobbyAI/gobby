//! Schedules the cancellation of a spawned session's run when its CLI clears, as
//! `stop_spawned_clear` does in `src/gobby/hooks/event_handlers/clear_identity.py`.
//!
//! Dormant. A spawned clear has no successor, so its run is cancelled. Python hands the
//! cancellation to the daemon loop; here the run's existing termination intent is recorded,
//! and the termination retry owner ([`crate::retry`]) carries it out. Nothing else stops,
//! captures or ends the run.

use std::fmt;

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::runs::{RunReadError, RunStatus};

/// The cleared session as the caller admitted it. Every field must still match the stored
/// row, or nothing is scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearedSession<'a> {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub source: &'a str,
    pub external_id: &'a str,
    /// The stored `sessions.session_type`.
    pub session_type: &'a str,
    /// The stored `sessions.status`, as the caller read it.
    pub status: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnedClear {
    /// The run's cancel intent is recorded, for the retry owner to carry out.
    Scheduled { run_id: Uuid },
    /// The run had already ended, so nothing was recorded.
    RunNotActive { run_id: Uuid, status: RunStatus },
    /// The bound run is gone, or its recorded child is another session, so nothing was
    /// recorded.
    RunMissing { run_id: Uuid },
    /// The session was not spawned, so a clear keeps it.
    Unmanaged,
}

/// Why no cancellation could be scheduled. Nothing was recorded.
#[derive(Debug)]
pub enum SpawnedClearUnavailable {
    SessionMissing,
    /// The stored session no longer matches the one the caller admitted.
    SessionChanged,
    /// The session was spawned but is bound to no run.
    SpawnedWithoutRun,
    Storage(RunReadError),
}

impl fmt::Display for SpawnedClearUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionMissing => f.write_str("the cleared session no longer exists"),
            Self::SessionChanged => f.write_str("the cleared session changed since admission"),
            Self::SpawnedWithoutRun => f.write_str("spawned clear has no bound agent run"),
            Self::Storage(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SpawnedClearUnavailable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::SessionMissing | Self::SessionChanged | Self::SpawnedWithoutRun => None,
        }
    }
}

impl From<RunReadError> for SpawnedClearUnavailable {
    fn from(error: RunReadError) -> Self {
        Self::Storage(error)
    }
}

/// Checks the cleared session under its row lock, then records its run's cancel intent in
/// the same fenced transaction.
pub async fn schedule_spawned_clear(
    _pool: &Pool,
    _session: &ClearedSession<'_>,
) -> Result<SpawnedClear, SpawnedClearUnavailable> {
    // RED 4330: the owner is not ported yet.
    Err(SpawnedClearUnavailable::Storage(RunReadError::Decode {
        column: "agent_run_id",
    }))
}
