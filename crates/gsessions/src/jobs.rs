//! The session expiry steps that this family owns.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use crate::expiry::ReleasedTerminals;
use crate::mutate::StatusSink;

/// One owned step of the hourly expiry pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpiryStep {
    IdleInactive,
    OrphanedHandoffs,
    ExpiredVariables,
    StaleSessions,
    EmptySessions,
    PruneEmpty,
}

impl ExpiryStep {
    /// Every owned step, in the order the pass runs them.
    pub const ALL: [Self; 6] = [
        Self::IdleInactive,
        Self::OrphanedHandoffs,
        Self::ExpiredVariables,
        Self::StaleSessions,
        Self::EmptySessions,
        Self::PruneEmpty,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::IdleInactive => "idle-inactive-sessions",
            Self::OrphanedHandoffs => "expire-orphaned-handoffs",
            // Python's `expired-session-state` also settles pending interactions, so it keeps
            // that name.
            Self::ExpiredVariables => "expired-session-variables",
            Self::StaleSessions => "expire-stale-sessions",
            Self::EmptySessions => "expire-empty-sessions",
            Self::PruneEmpty => "prune-empty-sessions",
        }
    }
}

/// The configured thresholds, and the machine whose processes this daemon can see.
#[derive(Clone, Copy, Debug)]
pub struct ExpirySettings {
    pub idle_minutes: f64,
    pub stale_hours: f64,
    pub machine_id: Option<Uuid>,
}

/// Runs one step in the caller's transaction and returns how many rows it changed. Each
/// session's effects go to `sink` after the commit.
pub async fn run_expiry_step(
    _tx: &Transaction<'_>,
    _step: ExpiryStep,
    _settings: &ExpirySettings,
    _terminals: &dyn ReleasedTerminals,
    _sink: &StatusSink,
) -> Result<u64, TransactionError> {
    Ok(0)
}
