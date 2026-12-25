//! Bounded-batch bulk deletes for project-wide graph cleanup.
//!
//! A project clear or orphan sweep runs as repeated `... LIMIT $limit ... RETURN count(*) AS
//! deleted` batches, each behind a [`BatchGate`] (the snapshot suspension) so no batch overlaps a
//! store `BGSAVE` fork. A caller with a time budget (content GC's orphan sweep, under the prune
//! deadline) passes its deadline: once it has passed, no further batch, timeout retry or query
//! starts, so the overrun is at most the one batch in flight, which the server query timeout
//! bounds, and the rest is reported as [`BatchOutcome::Deferred`]. A `BGSAVE` wait that reaches
//! the deadline defers the same way, before its batch starts. Callers without a budget
//! (`graph clear`, `graph rebuild`, `graph cleanup-orphans`, the index-time sweep) pass `None` and
//! run to completion.

use std::time::{Duration, Instant};

use anyhow::Context as _;
use gobby_core::falkor::GraphClient;
use gobby_core::falkor::suspension::{SnapshotSuspension, SnapshotWaitDeferred};
use serde_json::Value;

use super::CodeGraph;
use super::deletion::{cleanup_orphans_queries, clear_project_queries};
use crate::config::Context;
use crate::graph::code_graph::GraphReadError;
use crate::graph::typed_query::{TypedQuery, TypedValue};

/// Relationships deleted per batch.
pub(crate) const REL_BATCH: i64 = 5_000;
/// Nodes deleted per batch.
pub(crate) const NODE_BATCH: i64 = 5_000;
/// The smallest batch a server timeout halves down to; a timeout at this size is an error.
pub(crate) const MIN_BATCH: i64 = 100;

/// The FalkorDB server error for a query that hit its timeout; the write was rolled back.
const SERVER_TIMEOUT: &str = "Query timed out";

/// How a batched delete ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchOutcome {
    /// Every matching row is deleted; the count of rows deleted.
    Done(u64),
    /// The deadline passed with rows left; the count deleted so far.
    Deferred(u64),
}

impl BatchOutcome {
    fn deleted(self) -> u64 {
        match self {
            Self::Done(deleted) | Self::Deferred(deleted) => deleted,
        }
    }

    /// The outcome of a caller that passed no deadline, which therefore never defers: a
    /// [`Self::Deferred`] here is an error, so a partial delete is never reported as complete.
    pub(crate) fn require_done(self) -> anyhow::Result<u64> {
        match self {
            Self::Done(deleted) => Ok(deleted),
            Self::Deferred(deleted) => Err(anyhow::anyhow!(
                "graph delete stopped after {deleted} row(s) with rows left, although it ran with no deadline"
            )),
        }
    }
}

fn deadline_passed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Runs one delete batch and reports the query's `deleted` count.
pub(crate) trait BatchExecutor {
    fn run_batch(&mut self, query: &TypedQuery) -> anyhow::Result<u64>;
}

impl BatchExecutor for GraphClient {
    fn run_batch(&mut self, query: &TypedQuery) -> anyhow::Result<u64> {
        let rows = self.query(&query.cypher, Some(query.params.clone()))?;
        deleted_count(&rows)
    }
}

fn deleted_count(rows: &[gobby_core::falkor::Row]) -> anyhow::Result<u64> {
    rows.first()
        .and_then(|row| row.get("deleted"))
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("graph delete batch returned no `deleted` count"))
}

/// Re-asserted before every batch: the snapshot suspension in production.
pub(crate) trait BatchGate {
    fn ensure(&mut self, deadline: Option<Instant>) -> anyhow::Result<()>;
}

/// The gate of a path that takes no suspension (per-file and index-time sweeps): batches stay
/// bounded but neither suspend snapshots nor wait out a `BGSAVE`.
pub(crate) struct Unsuspended;

impl BatchGate for Unsuspended {
    fn ensure(&mut self, _deadline: Option<Instant>) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Run `query` in batches of at most `limit` rows (bound to `$limit`) until a batch deletes fewer
/// than its limit, halving the limit on a server `Query timed out` down to [`MIN_BATCH`]. The
/// first batch runs unless the gate's `BGSAVE` wait reaches `deadline`; once `deadline` has
/// passed, a full batch or a server timeout returns [`BatchOutcome::Deferred`] instead of
/// starting another attempt. A gate that reports [`SnapshotWaitDeferred`] also defers.
pub(crate) fn execute_batched(
    executor: &mut impl BatchExecutor,
    gate: &mut impl BatchGate,
    query: TypedQuery,
    limit: i64,
    deadline: Option<Instant>,
) -> anyhow::Result<BatchOutcome> {
    let mut limit = limit.max(MIN_BATCH);
    let mut query = query;
    let mut total = 0_u64;
    loop {
        match gate.ensure(deadline) {
            Ok(()) => {}
            // The fork was still running at the deadline; nothing was written under it.
            Err(error) if SnapshotWaitDeferred::is_in(&error) => {
                return Ok(BatchOutcome::Deferred(total));
            }
            Err(error) => return Err(error),
        }
        query.insert_param("limit", TypedValue::Integer(limit))?;
        let deleted = match executor.run_batch(&query) {
            Ok(deleted) => deleted,
            Err(error) if error.is::<OrphanGraphDeadline>() => {
                return Ok(BatchOutcome::Deferred(total));
            }
            Err(error) if limit > MIN_BATCH && format!("{error:#}").contains(SERVER_TIMEOUT) => {
                // The timed-out batch was rolled back; past the deadline it is left for later.
                if deadline_passed(deadline) {
                    return Ok(BatchOutcome::Deferred(total));
                }
                limit = (limit / 2).max(MIN_BATCH);
                continue;
            }
            Err(error) => return Err(error),
        };
        total += deleted;
        if deleted < u64::try_from(limit)? {
            return Ok(BatchOutcome::Done(total));
        }
        if deadline_passed(deadline) {
            return Ok(BatchOutcome::Deferred(total));
        }
    }
}

#[derive(Debug)]
pub(super) struct OrphanGraphDeadline;

impl std::fmt::Display for OrphanGraphDeadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("orphan graph cleanup deadline reached")
    }
}

impl std::error::Error for OrphanGraphDeadline {}

pub(super) fn orphan_graph_budget(deadline: Instant) -> anyhow::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.as_millis() == 0 {
        return Err(OrphanGraphDeadline.into());
    }
    Ok(remaining)
}

struct OrphanBatchExecutor<'a> {
    client: &'a mut GraphClient,
    deadline: Instant,
}

impl BatchExecutor for OrphanBatchExecutor<'_> {
    fn run_batch(&mut self, query: &TypedQuery) -> anyhow::Result<u64> {
        let budget = orphan_graph_budget(self.deadline)?;
        match self
            .client
            .query_with_budget(&query.cypher, Some(query.params.clone()), budget)
        {
            Ok(rows) => deleted_count(&rows),
            Err(_) if deadline_passed(Some(self.deadline)) => Err(OrphanGraphDeadline.into()),
            Err(error) => Err(error),
        }
    }
}

/// Run each query to completion in order, summing the deletes; stops at the first deferral, and
/// starts no later query once `deadline` has passed.
fn execute_all_batched(
    executor: &mut impl BatchExecutor,
    gate: &mut impl BatchGate,
    queries: impl IntoIterator<Item = (TypedQuery, i64)>,
    deadline: Option<Instant>,
) -> anyhow::Result<BatchOutcome> {
    let mut total = 0_u64;
    for (index, (query, limit)) in queries.into_iter().enumerate() {
        if index > 0 && deadline_passed(deadline) {
            return Ok(BatchOutcome::Deferred(total));
        }
        let outcome = execute_batched(executor, gate, query, limit, deadline)?;
        total += outcome.deleted();
        if let BatchOutcome::Deferred(_) = outcome {
            return Ok(BatchOutcome::Deferred(total));
        }
    }
    Ok(BatchOutcome::Done(total))
}

impl CodeGraph<'_> {
    /// Clear this project's namespace in bounded batches: relationships first, then nodes.
    pub(crate) fn clear_project_in_batches(
        &mut self,
        gate: &mut impl BatchGate,
        deadline: Option<Instant>,
    ) -> anyhow::Result<BatchOutcome> {
        clear_project_batches(self.project_id, self.client, gate, deadline)
    }

    pub(super) fn clear_orphan_in_batches(
        &mut self,
        gate: &mut impl BatchGate,
        deadline: Instant,
    ) -> anyhow::Result<BatchOutcome> {
        let mut executor = OrphanBatchExecutor {
            client: self.client,
            deadline,
        };
        clear_project_batches(self.project_id, &mut executor, gate, Some(deadline))
    }

    /// Delete this project's orphan placeholders in bounded batches.
    pub(crate) fn cleanup_orphans_in_batches(
        &mut self,
        gate: &mut impl BatchGate,
        deadline: Option<Instant>,
    ) -> anyhow::Result<BatchOutcome> {
        let queries = cleanup_orphans_queries(self.project_id)?
            .into_iter()
            .map(|query| (query, NODE_BATCH));
        execute_all_batched(self.client, gate, queries, deadline)
    }
}

fn clear_project_batches(
    project_id: &str,
    executor: &mut impl BatchExecutor,
    gate: &mut impl BatchGate,
    deadline: Option<Instant>,
) -> anyhow::Result<BatchOutcome> {
    let queries = clear_project_queries(project_id)?;
    let relationship_queries = queries
        .len()
        .saturating_sub(super::deletion::NODE_LABELS.len());
    let limited = queries.into_iter().enumerate().map(|(index, query)| {
        let limit = if index < relationship_queries {
            REL_BATCH
        } else {
            NODE_BATCH
        };
        (query, limit)
    });
    execute_all_batched(executor, gate, limited, deadline)
}

/// One bulk operation's hold on the store's snapshot schedule, released when it is dropped
/// (errors and unwinding included).
pub(crate) struct SnapshotHold {
    /// `None` only while a test observer stands in for the store.
    suspension: Option<SnapshotSuspension>,
    /// The store (`host`, `port`) this hold suspends.
    store: (String, u16),
    #[cfg(test)]
    ensures_before_failure: Option<usize>,
}

impl SnapshotHold {
    /// Suspend snapshots on the graph store `ctx` names, waiting for an in-progress `BGSAVE` no
    /// later than `deadline`; refuses when none is configured or the store refuses the
    /// suspension.
    pub(crate) fn acquire(ctx: &Context, deadline: Option<Instant>) -> anyhow::Result<Self> {
        Self::acquire_inner(ctx, deadline, None)
    }

    pub(crate) fn acquire_bounded(
        ctx: &Context,
        work: Instant,
        cleanup: Instant,
    ) -> anyhow::Result<Self> {
        Self::acquire_inner(ctx, Some(work), Some(cleanup))
    }

    fn acquire_inner(
        ctx: &Context,
        deadline: Option<Instant>,
        cleanup: Option<Instant>,
    ) -> anyhow::Result<Self> {
        let config = ctx.falkordb.as_ref().ok_or(GraphReadError::NotConfigured)?;
        let store = (config.host.clone(), config.port);
        #[cfg(test)]
        if hold_observer::record_acquire(deadline) {
            return Ok(Self {
                suspension: None,
                store,
                ensures_before_failure: hold_observer::failure_after(),
            });
        }
        let config = config.connection_config();
        let suspension = match (deadline, cleanup) {
            (Some(work), Some(cleanup)) => {
                SnapshotSuspension::acquire_bounded(&config, work, cleanup)
            }
            _ => SnapshotSuspension::acquire(&config, deadline),
        }
        .context("suspend FalkorDB snapshots for a bulk graph delete")?;
        Ok(Self {
            suspension: Some(suspension),
            store,
            #[cfg(test)]
            ensures_before_failure: hold_observer::failure_after(),
        })
    }

    fn suspends(&self, ctx: &Context) -> bool {
        ctx.falkordb.as_ref().is_some_and(|config| {
            (config.host.as_str(), config.port) == (self.store.0.as_str(), self.store.1)
        })
    }
}

/// A snapshot hold could no longer protect the next graph write.
#[derive(Debug)]
pub(crate) struct SnapshotHoldFailure(anyhow::Error);

impl std::fmt::Display for SnapshotHoldFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for SnapshotHoldFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

impl BatchGate for SnapshotHold {
    fn ensure(&mut self, deadline: Option<Instant>) -> anyhow::Result<()> {
        #[cfg(test)]
        if let Some(remaining) = &mut self.ensures_before_failure {
            if *remaining == 0 {
                return Err(SnapshotHoldFailure(anyhow::anyhow!(
                    "snapshot suspension heartbeat failed: test connection lost"
                ))
                .into());
            }
            *remaining -= 1;
        }
        let Some(suspension) = self.suspension.as_mut() else {
            return Ok(());
        };
        match suspension.ensure(deadline) {
            Err(error) if !SnapshotWaitDeferred::is_in(&error) => {
                Err(SnapshotHoldFailure(error).into())
            }
            outcome => outcome,
        }
    }
}

#[cfg(test)]
impl Drop for SnapshotHold {
    fn drop(&mut self) {
        if self.suspension.is_none() {
            hold_observer::record(hold_observer::HoldEvent::Released);
        }
    }
}

/// A hold taken only when a run first deletes from the graph, so a run that deletes nothing
/// suspends nothing. It follows the store of the context it is asked for.
#[derive(Default)]
pub(crate) struct LazySnapshotHold {
    hold: Option<SnapshotHold>,
}

impl LazySnapshotHold {
    /// The hold on `ctx`'s store, acquired now if this run holds none for it yet, otherwise
    /// re-asserted (saves off, no `BGSAVE` running), in either case waiting no later than
    /// `deadline`, before the caller's next graph delete. A failed re-assert keeps the hold for
    /// the next attempt.
    pub(crate) fn ensure(
        &mut self,
        ctx: &Context,
        deadline: Option<Instant>,
    ) -> anyhow::Result<&mut SnapshotHold> {
        match &mut self.hold {
            Some(hold) if hold.suspends(ctx) => hold.ensure(deadline)?,
            slot => {
                // Another store's hold (or none): release it before suspending this one.
                *slot = None;
                *slot = Some(SnapshotHold::acquire(ctx, deadline)?);
            }
        }
        self.hold
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("snapshot hold missing after acquire"))
    }
}

/// Test observer for snapshot holds: the bulk lifecycle commands report each hold they acquire
/// and release, with no store contacted while an observer runs.
#[cfg(test)]
pub(crate) mod hold_observer {
    use std::cell::RefCell;
    use std::time::Instant;

    /// One snapshot-hold transition seen by [`observe_holds`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum HoldEvent {
        Acquired,
        Released,
    }

    thread_local! {
        static EVENTS: RefCell<Option<Vec<HoldEvent>>> = const { RefCell::new(None) };
        static ACQUIRE_DEADLINES: RefCell<Vec<Option<Instant>>> = const { RefCell::new(Vec::new()) };
        static FAIL_AFTER_ENSURES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    pub(crate) fn with_ensure_failure_after<T>(
        successful_ensures: usize,
        f: impl FnOnce() -> T,
    ) -> T {
        let previous =
            FAIL_AFTER_ENSURES.with(|remaining| remaining.replace(Some(successful_ensures)));
        let result = f();
        FAIL_AFTER_ENSURES.with(|remaining| remaining.set(previous));
        result
    }

    pub(super) fn failure_after() -> Option<usize> {
        FAIL_AFTER_ENSURES.with(std::cell::Cell::get)
    }

    /// Run `f` under [`observe_holds`], returning its value and the deadline each acquired hold
    /// was given, in order.
    pub(crate) fn observe_acquire_deadlines<T>(f: impl FnOnce() -> T) -> (T, Vec<Option<Instant>>) {
        let previous = ACQUIRE_DEADLINES.with(RefCell::take);
        let (value, _) = observe_holds(f);
        let deadlines = ACQUIRE_DEADLINES.with(|deadlines| deadlines.replace(previous));
        (value, deadlines)
    }

    /// Record an acquire given `deadline` when an observer runs on this thread; `false` when none
    /// does.
    pub(super) fn record_acquire(deadline: Option<Instant>) -> bool {
        let observed = record(HoldEvent::Acquired);
        if observed {
            ACQUIRE_DEADLINES.with(|deadlines| deadlines.borrow_mut().push(deadline));
        }
        observed
    }

    /// Run `f` with holds observed on this thread, returning its value and the holds' events.
    pub(crate) fn observe_holds<T>(f: impl FnOnce() -> T) -> (T, Vec<HoldEvent>) {
        let previous = EVENTS.with(|events| events.replace(Some(Vec::new())));
        let value = f();
        let events = EVENTS
            .with(|events| events.replace(previous))
            .unwrap_or_default();
        (value, events)
    }

    /// Record `event` when an observer runs on this thread; `false` when none does.
    pub(super) fn record(event: HoldEvent) -> bool {
        EVENTS.with(|events| {
            events
                .borrow_mut()
                .as_mut()
                .map(|events| events.push(event))
                .is_some()
        })
    }
}

#[cfg(test)]
mod tests;
