//! The observation lane: the native observation ports a delivery's handlers read, and the
//! response observers the dispatch pass calls after a handled hook.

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

/// The lane's bound observation services, built once per door.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "S-b #26897 stores the lane in Lanes and reads it")
)]
pub struct ObservationLane {
    pool: Arc<Pool>,
    usage: Box<dyn UsageBroadcast + Send>,
    observers: Box<dyn ResponseObservers + Send + Sync>,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "S-b #26897 stores the lane in Lanes and reads it")
)]
impl ObservationLane {
    /// The observation ports for one admitted delivery, over the pieces the door builds for it.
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

    /// The response observers. They enrich only: the WebSocket feed is the broadcast lane's.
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
    fn publish<'a>(&'a self, _: WakeBinding<'a>, _: Option<&'a str>) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

struct NoObservers;

impl ResponseObservers for NoObservers {
    fn enrich<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a mut HookResponse,
        _: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn broadcast<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
#[path = "observation/tests.rs"]
mod tests;
