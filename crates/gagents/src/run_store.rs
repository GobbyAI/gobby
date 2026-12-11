//! The run candidate read a list joins inside the caller's snapshot.
//!
//! Dormant. Nothing implements [`RunCandidateRead`] yet; the agents rows supply the hub
//! implementation. Session predicates are not part of the selector: the list read applies
//! them after it reads the sessions through gsessions, so no agents query joins sessions.

use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;

use crate::runs::{AgentRunRow, RunReadError, RunStatus};

/// The runs a list read asks for before any session predicate applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunCandidates {
    /// Only runs in this status, or every status when `None`.
    pub status: Option<RunStatus>,
}

/// Reads list candidates inside the caller's transaction, so they share its snapshot.
pub trait RunCandidateRead: Send + Sync {
    /// Every run the selector matches, in no particular order.
    fn run_candidates<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        selector: &'a RunCandidates,
    ) -> BoxFut<'a, Result<Vec<AgentRunRow>, RunReadError>>;
}
