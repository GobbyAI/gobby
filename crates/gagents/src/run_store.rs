//! The run candidate read a list joins inside the caller's snapshot.
//!
//! Dormant. Nothing implements [`RunCandidateRead`] yet; the agents rows supply the hub
//! implementation. Session predicates are not part of the selector: the list read applies
//! them after it reads the sessions through gsessions, so no agents query joins sessions.

use std::{num::NonZeroUsize, time::SystemTime};

use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::run_reads::RunSummary;
use crate::runs::{RunReadError, RunStatus};

/// The last run from the preceding unfiltered batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunCursor {
    pub created_at: SystemTime,
    pub id: Uuid,
}

/// The batch a list read asks for before any session predicate applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunCandidates {
    /// Only runs in this status, or every status when `None`.
    pub status: Option<RunStatus>,
    pub after: Option<RunCursor>,
    pub batch: NonZeroUsize,
}

/// Reads list candidates inside the caller's transaction, so they share its snapshot.
pub trait RunCandidateRead: Send + Sync {
    /// Returns at most `batch` runs ordered by `created_at DESC, id DESC`, all
    /// strictly after the cursor in that order when a cursor is present.
    ///
    /// Each `created_at` is the stored value, and the cursor compares it at
    /// exact microsecond precision. Rounding can skip or repeat a run. Python orders by
    /// `created_at DESC` alone, so the descending ID tie-break is new.
    ///
    /// Only a batch shorter than `batch` signals the end of the candidates.
    /// A full batch can leave few or no runs after the project filter.
    fn run_candidates<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        selector: &'a RunCandidates,
    ) -> BoxFut<'a, Result<Vec<RunSummary>, RunReadError>>;
}
