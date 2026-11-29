//! Bounded-batch bulk deletes for project-wide graph cleanup.
//!
//! A project clear or orphan sweep runs as repeated `... LIMIT $limit ... RETURN count(*) AS
//! deleted` batches, each behind a [`BatchGate`] (the snapshot suspension) so no batch overlaps a
//! store `BGSAVE` fork, and stops at a deadline so a scheduled caller never outruns its budget.

use std::time::Instant;

use gobby_core::falkor::GraphClient;

use super::CodeGraph;
use crate::graph::typed_query::TypedQuery;

/// Relationships deleted per batch.
pub(crate) const REL_BATCH: i64 = 5_000;
/// The smallest batch a server timeout halves down to; a timeout at this size is an error.
pub(crate) const MIN_BATCH: i64 = 100;

/// How a batched delete ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchOutcome {
    /// Every matching row is deleted; the count of rows deleted.
    Done(u64),
    /// The deadline passed with rows left; the count deleted so far.
    Deferred(u64),
}

/// Runs one delete batch and reports the query's `deleted` count.
pub(crate) trait BatchExecutor {
    fn run_batch(&mut self, query: &TypedQuery) -> anyhow::Result<u64>;
}

impl BatchExecutor for GraphClient {
    fn run_batch(&mut self, query: &TypedQuery) -> anyhow::Result<u64> {
        let _ = query;
        anyhow::bail!("bounded graph delete batches land in plan commit 4 green")
    }
}

/// Re-asserted before every batch: the snapshot suspension in production.
pub(crate) trait BatchGate {
    fn ensure(&mut self, deadline: Option<Instant>) -> anyhow::Result<()>;
}

/// Run `query` in batches of at most `limit` rows (bound to `$limit`) until a batch deletes fewer
/// than its limit, halving the limit on a server `Query timed out` down to [`MIN_BATCH`], and
/// returning [`BatchOutcome::Deferred`] once `deadline` passes after a full batch.
pub(crate) fn execute_batched(
    executor: &mut impl BatchExecutor,
    gate: &mut impl BatchGate,
    query: TypedQuery,
    limit: i64,
    deadline: Option<Instant>,
) -> anyhow::Result<BatchOutcome> {
    // Red stub (plan commit 4 green replaces it): one unbound, ungated-first pass, no loop.
    let _ = limit;
    let deleted = executor.run_batch(&query)?;
    gate.ensure(deadline)?;
    Ok(BatchOutcome::Done(deleted))
}

impl CodeGraph<'_> {
    /// Clear this project's namespace in bounded batches: relationships first, then nodes.
    pub(crate) fn clear_project_in_batches(
        &mut self,
        gate: &mut impl BatchGate,
        deadline: Option<Instant>,
    ) -> anyhow::Result<BatchOutcome> {
        let _ = (gate, deadline);
        Ok(BatchOutcome::Done(0))
    }
}

/// Test observer for snapshot holds: the bulk lifecycle commands report each hold they acquire
/// and release, with no store contacted while an observer runs.
#[cfg(test)]
pub(crate) mod hold_observer {
    /// One snapshot-hold transition seen by [`observe_holds`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum HoldEvent {
        Acquired,
        Released,
    }

    /// Run `f` with holds observed on this thread, returning its value and the holds' events.
    pub(crate) fn observe_holds<T>(f: impl FnOnce() -> T) -> (T, Vec<HoldEvent>) {
        (f(), Vec::new())
    }
}

#[cfg(test)]
mod tests;
