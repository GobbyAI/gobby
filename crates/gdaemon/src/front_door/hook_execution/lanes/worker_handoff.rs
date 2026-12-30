//! The worker handoff lane. Each staged handoff a hook triggers, T17 (after a tool), A22
//! (stop), M8 (compact boundary) and A27 (Codex compact watch), hops into Python through the
//! D75 `handoff_delivery` worker op, which owns the claim and the pane delivery until TERM-HOST
//! moves at CP-WAVE5-CUT.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::HookEvent;

use super::{LaneHandles, WorkerHandoff};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::composer::worker_handoff::OwnedWorkerHandoff;
use crate::hook_handoff_delivery::ProductionHandoff;
use crate::lifecycle::worker_ops::WorkerOps;

pub(super) fn worker_handoff(handles: &LaneHandles) -> Arc<dyn WorkerHandoff> {
    Arc::new(OwnedWorkerHandoff {
        pool: Arc::clone(&handles.pool),
        worker: WorkerOps::clone(&handles.worker_ops),
    })
}

pub(super) struct NativeLane(pub Option<Arc<ProductionHandoff>>);

impl WorkerHandoff for NativeLane {
    fn after_tool<'a>(&'a self, binding: WakeBinding<'a>, event: &'a HookEvent) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if let Some(owner) = &self.0 {
                owner.after_tool(binding, event).await;
            }
        })
    }

    fn stop<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if let Some(owner) = &self.0 {
                owner.stop(binding).await;
            }
        })
    }

    fn compact_boundary<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if let Some(owner) = &self.0 {
                owner.compact_boundary(binding).await;
            }
        })
    }

    fn codex_compact_watch<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if let Some(owner) = &self.0 {
                owner.codex_compact_watch(binding).await;
            }
        })
    }

    fn continue_native<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, bool> {
        Box::pin(async move {
            if let Some(owner) = &self.0 {
                owner.continue_handoff(binding).await;
            }
            true
        })
    }
}
