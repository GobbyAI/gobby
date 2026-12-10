//! Optional staged input for a one-shot child with a live stdout pipe.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{CancelSignal, ChildError, RunOutcome, RunSpec};

/// A predicate on complete stdout lines, including the terminating newline.
pub type LinePredicate = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// Deliver remaining input after a bounded wait for a matching stdout line.
pub struct StagedInput {
    pub rest: Vec<u8>,
    pub bound: Duration,
    pub line_limit: usize,
    pub matches: LinePredicate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageCause {
    StdoutEnded,
    BoundExpired,
}

/// Run a child with the first chunk in `spec.stdin` and an optional second stage.
pub async fn run_staged(
    _spec: RunSpec<'_>,
    _stage: StagedInput,
    _deadline: Instant,
    _cancel: CancelSignal,
) -> RunOutcome {
    // RED: the staged runner has no implementation yet.
    RunOutcome::SpawnFailed(ChildError::LaunchFailed)
}
