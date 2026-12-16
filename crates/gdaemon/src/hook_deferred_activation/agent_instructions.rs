//! Agent preamble adapter for deferred hook startup.

use std::sync::Arc;

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::{HookEvent, HookResponse};

pub struct HubAgentInstructions;

impl HubAgentInstructions {
    pub fn new(_pool: Arc<Pool>) -> Self {
        Self
    }

    pub fn inject<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session: &'a SessionRow,
        _response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }
}
