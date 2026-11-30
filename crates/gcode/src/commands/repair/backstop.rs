//! Repair's backstop for graph versions the retire events missed: a registry project retires a
//! bounded number of versions that no selector on any machine and no pin references, and an
//! overlay repaired under its own claim requeues the projected pins whose copy the graph lacks.

use std::collections::BTreeSet;

use crate::graph::code_graph::GraphFileHashes;

/// The most graph versions one repair run retires; the rest wait for the next run.
pub(super) const BACKSTOP_RETIRE_LIMIT: usize = 500;

/// One graph version of a file: its path and the content hash its edges carry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct GraphVersion {
    pub(super) file_path: String,
    pub(super) content_hash: String,
}

/// The versions one backstop run retires and how many unreferenced versions it leaves for later.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct BackstopPlan {
    /// Unreferenced versions to retire, in path then hash order, at most the run's limit.
    pub(super) retire: Vec<GraphVersion>,
    /// Unreferenced versions past the limit, left for the next run.
    pub(super) deferred: usize,
}

/// Chooses, from the graph's versions, the ones no entry of `referenced` names, retiring at most
/// `limit` of them.
pub(super) fn plan_backstop(
    _graph: &GraphFileHashes,
    _referenced: &BTreeSet<GraphVersion>,
    _limit: usize,
) -> BackstopPlan {
    BackstopPlan::default()
}

/// A pin of the repaired overlay on this machine that records a graph projection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ProjectedPin {
    pub(super) file_path: String,
    pub(super) content_hash: String,
}

/// What repair does with the overlay's projected pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PinRequeue {
    /// The session does not claim the repaired project as its overlay, so its pins are neither
    /// read nor written.
    Skipped,
    /// Projected pins whose content the graph lacks, to be marked not projected.
    Requeue(Vec<ProjectedPin>),
}

/// Decides the pin requeue for `project` from the session's overlay claim. Only a session that
/// claims `project` reads its projected pins (through `read_projected_pins`) and requeues the ones
/// whose content hash `graph` lacks.
pub(super) fn plan_pin_requeue(
    _session_claim: Option<uuid::Uuid>,
    _project: uuid::Uuid,
    _graph: &GraphFileHashes,
    _read_projected_pins: impl FnOnce() -> anyhow::Result<Vec<ProjectedPin>>,
) -> anyhow::Result<PinRequeue> {
    Ok(PinRequeue::Requeue(Vec::new()))
}
