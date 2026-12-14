//! Dormant handler binding for Grok pending context.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookEvent, HookResponse};

use crate::seams::{GrokPendingContext, PendingContextError};

pub struct GrokPendingOwner<'a> {
    _pool: &'a Pool,
}

impl<'a> GrokPendingOwner<'a> {
    pub fn new(pool: &'a Pool) -> Self {
        Self { _pool: pool }
    }
}

impl GrokPendingContext for GrokPendingOwner<'_> {
    fn mark_briefing_turn<'a>(
        &'a self,
        _event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(async { Ok(()) })
    }

    fn process_response<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(async { Ok(()) })
    }

    fn flush_response<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests;
