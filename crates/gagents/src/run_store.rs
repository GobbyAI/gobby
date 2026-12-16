//! The run candidate read a list joins inside the caller's snapshot.
//!
//! The hub implementation is [`crate::runs::store::HubRuns`], which the run list route
//! binds. The candidate query applies the parent-project predicate itself, before its
//! batch limit; the list read then reads child session statuses through gsessions.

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

/// The batch a list read asks for, with its filters applied before the batch limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunCandidates {
    /// Only runs in this status, or every status when `None`.
    pub status: Option<RunStatus>,
    /// Only runs whose parent session is in this project, or every project when `None`.
    pub project: Option<Uuid>,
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
    /// The status and project filters apply before the limit, so every returned run
    /// matches them. Only a batch shorter than `batch` signals the end of the candidates.
    fn run_candidates<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        selector: &'a RunCandidates,
    ) -> BoxFut<'a, Result<Vec<RunSummary>, RunReadError>>;
}
