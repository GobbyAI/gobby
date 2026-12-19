//! The worker handoff adapters. Unbound: nothing staged, as the door does today.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::HookEvent;

use super::{LaneHandles, WorkerHandoff};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

pub(super) fn worker_handoff(_handles: &LaneHandles) -> Arc<dyn WorkerHandoff> {
    Arc::new(UnboundWorkerHandoff)
}

struct UnboundWorkerHandoff;

impl WorkerHandoff for UnboundWorkerHandoff {
    fn after_tool<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn stop<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn compact_boundary<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn codex_compact_watch<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}
