//! The agent run domain: the run row, the read that joins a caller's transaction, and the
//! completion hand-off.
//!
//! [`store::HubRuns`] implements [`RunRowRead`] for the hub. Production callers
//! will bind it when the run list and detail routes move to Rust.

pub mod child_session;
pub mod completion;
pub mod dispatch_refresh;
pub mod relaunch;
pub mod restart;
pub mod row;
pub mod store;

use std::fmt;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_terminals::repository::RepositoryError;
use uuid::Uuid;

pub use row::{AgentRunRow, RunStatus, TerminalAction};

/// Why a run row could not be read.
#[derive(Debug)]
pub enum RunReadError {
    /// The statement failed inside the caller's transaction.
    Transaction(TransactionError),
    /// A stored value does not decode into the row's type.
    Decode { column: &'static str },
    /// The run's terminal row does not decode.
    Terminal(serde_json::Error),
    /// The run's sessions could not be changed.
    Sessions(DomainError),
    /// The run's daemon resume successor chain returns to a run it already passed.
    ResumeChain,
    /// The requested remote stop hold could not be recorded for this attempt.
    RemoteStopHoldConflict,
}

impl fmt::Display for RunReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transaction(error) => error.fmt(f),
            Self::Terminal(_) => f.write_str("the run's terminal row does not decode"),
            Self::Sessions(error) => error.fmt(f),
            Self::Decode { column } => {
                write!(
                    f,
                    "agent_runs.{column} holds a value the run row cannot carry"
                )
            }
            Self::ResumeChain => f.write_str("the run's daemon resume successor chain has a cycle"),
            Self::RemoteStopHoldConflict => f.write_str("the run's remote stop hold was refused"),
        }
    }
}

impl std::error::Error for RunReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transaction(error) => Some(error),
            Self::Terminal(error) => Some(error),
            Self::Sessions(error) => Some(error),
            Self::Decode { .. } | Self::ResumeChain | Self::RemoteStopHoldConflict => None,
        }
    }
}

impl From<TransactionError> for RunReadError {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

impl From<RepositoryError> for RunReadError {
    fn from(error: RepositoryError) -> Self {
        match error {
            RepositoryError::Database(error) => Self::Transaction(error),
            RepositoryError::Encoding(error) => Self::Terminal(error),
        }
    }
}

impl From<DomainError> for RunReadError {
    fn from(error: DomainError) -> Self {
        Self::Sessions(error)
    }
}

/// Reads one run inside the caller's transaction, so the row shares the caller's snapshot.
pub trait RunRowRead: Send + Sync {
    /// The run with `run_id`, or `None` when no such run exists.
    fn run_row<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        run_id: Uuid,
    ) -> BoxFut<'a, Result<Option<AgentRunRow>, RunReadError>>;
}
