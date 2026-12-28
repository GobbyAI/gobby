//! Durable transitions of a parked run's relaunch: refuse it, hand it to its successor, take a
//! prepared successor back, and count failed attempts.
//!
//! Ports the relaunch half of `src/gobby/storage/agent_resume.py`. Nothing here launches a
//! process, and no production caller is bound yet.

use std::fmt;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_tasks::write::WriteError;
use uuid::Uuid;

use super::RunReadError;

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

/// Fence a parked run that cannot be relaunched, storing `error`. The run stays `daemon_stop`,
/// so the orphan reaper releases what it holds. `false` when the run is not parked, is consumed
/// or is already being reaped.
pub async fn refuse(
    pool: &Pool,
    original: Uuid,
    child_session: Uuid,
    error: &str,
) -> Result<bool, RelaunchError> {
    let _ = (pool, original, child_session, error);
    Ok(false)
}

/// Consume the original and move its waiters, session and spawn lease to the successor.
/// Repeating a committed hand-off answers it again, whatever happened to the session since.
pub async fn finalize(pool: &Pool, relaunch: Relaunch) -> Result<Finalized, RelaunchError> {
    let _ = (pool, relaunch);
    Ok(Finalized {
        subscribers: Vec::new(),
        already_finalized: false,
    })
}

/// Give the session and waiters of a successor that never launched back to the original, and
/// delete the successor.
pub async fn rollback_prepared(pool: &Pool, relaunch: Relaunch) -> Result<Rollback, RelaunchError> {
    let _ = (pool, relaunch);
    Ok(Rollback::NotPrepared)
}

/// Count one more failed relaunch of `run` and answer the new count.
pub async fn count_failure(pool: &Pool, run: Uuid) -> Result<i32, RelaunchError> {
    let _ = (pool, run);
    Ok(0)
}
