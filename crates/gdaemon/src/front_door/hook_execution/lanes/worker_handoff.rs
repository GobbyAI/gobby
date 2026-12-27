//! The worker handoff lane. Each staged handoff a hook triggers, T17 (after a tool), A22
//! (stop), M8 (compact boundary) and A27 (Codex compact watch), hops into Python through the
//! D75 `handoff_delivery` worker op, which owns the claim and the pane delivery until TERM-HOST
//! moves at CP-WAVE5-CUT.

use std::sync::Arc;

use super::{LaneHandles, WorkerHandoff};
use crate::hook_handlers::composer::worker_handoff::OwnedWorkerHandoff;
use crate::lifecycle::worker_ops::WorkerOps;

pub(super) fn worker_handoff(handles: &LaneHandles) -> Arc<dyn WorkerHandoff> {
    Arc::new(OwnedWorkerHandoff {
        pool: Arc::clone(&handles.pool),
        worker: WorkerOps::clone(&handles.worker_ops),
        pool: Arc::clone(&handles.pool),
    })
}
