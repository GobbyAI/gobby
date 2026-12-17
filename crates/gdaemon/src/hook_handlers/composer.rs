//! Dormant handler boundary for the admitted hook dispatcher.

use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::{HandlerError, HookHandlers};
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

use super::{session_start, unavailable};

pub mod provider_recovery;
pub mod worker_compact;

pub struct DormantHookHandlers;

impl HookHandlers for DormantHookHandlers {
    fn has_handler(&self, _: HookEventType) -> bool {
        true
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(session_start::session_start(event))
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.handle_event(event)
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move { Err(unavailable(event.event_type)) })
    }
}

#[cfg(test)]
#[path = "composer/tests.rs"]
mod tests;
