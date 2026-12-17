//! Dormant WebSocket hook response observer.

use gobby_core::{family::FramePublisher, route_family::BoxFut};
use gobby_ingress::pipeline::{DispatchError, ordering::ResponseObservers};
use gobby_workflows::event::{ContextPart, HookEvent, HookResponse};

/// Settings supplied by the current configuration epoch.
#[derive(Debug, Default)]
pub struct HookBroadcastSettings {
    pub enabled: bool,
    pub broadcast_events: Vec<String>,
    pub include_payload: bool,
}

/// Publish hook frames and forward enrichment to the existing observer.
pub struct NativeResponseObservers<'a> {
    enricher: &'a dyn ResponseObservers,
}

impl<'a> NativeResponseObservers<'a> {
    pub fn new(
        enricher: &'a dyn ResponseObservers,
        _publisher: &'a dyn FramePublisher,
        _settings: Option<&'a HookBroadcastSettings>,
    ) -> Self {
        Self { enricher }
    }
}

impl ResponseObservers for NativeResponseObservers<'_> {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.enricher.enrich(event, response, workflow_context)
    }

    fn broadcast<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests;
