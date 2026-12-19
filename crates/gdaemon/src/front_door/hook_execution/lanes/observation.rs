//! The observation lane: hook observation ports and the response observers. Unbound: no usage
//! broadcast, and enrich and broadcast leave the response unchanged, as the door does today.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::ordering::ResponseObservers;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::event::{ContextPart, HookEvent, HookResponse};

use super::LaneHandles;
use crate::hook_handlers::composer::observation_ports::{NativeObservation, UsageBroadcast};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::session_start::response::native::SessionStartRuntime;

/// The observation lane's part, built once from the shared handles.
pub struct ObservationLane {
    pool: Arc<Pool>,
    usage: Box<dyn UsageBroadcast + Send>,
    observers: Box<dyn ResponseObservers + Send + Sync>,
}

impl ObservationLane {
    /// The observation ports for one delivery.
    pub fn ports<'a>(
        &'a self,
        rows: &'a HookRows<'a>,
        status: &'a StatusSink,
        binding: Option<WakeBinding<'a>>,
        models: &'a dyn SessionStartRuntime,
    ) -> NativeObservation<'a> {
        NativeObservation {
            pool: &self.pool,
            rows,
            status,
            binding,
            models,
            usage: &*self.usage,
        }
    }

    /// The response observers the composition enriches through.
    pub fn observers(&self) -> &(dyn ResponseObservers + Send + Sync) {
        &*self.observers
    }
}

pub(super) fn bind(handles: &LaneHandles) -> ObservationLane {
    ObservationLane {
        pool: Arc::clone(&handles.pool),
        usage: Box::new(NoUsage),
        observers: Box::new(NoObservers),
    }
}

struct NoUsage;

impl UsageBroadcast for NoUsage {
    fn publish<'a>(&'a self, _binding: WakeBinding<'a>, _model: Option<&'a str>) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

struct NoObservers;

impl ResponseObservers for NoObservers {
    fn enrich<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a mut HookResponse,
        _workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn broadcast<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}
