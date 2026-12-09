//! Deferred session activation boundary for admitted deliveries.

use std::time::Instant;

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookEvent, HookResponse};

use crate::seams::{GrokPendingContext, HandlerError, PendingContextError};

#[cfg(test)]
mod tests;

/// Owner operations for deferred activation; the admitted manager retains authority.
pub trait DeferredMaterialization: Send + Sync {
    fn has_deferred_help_activation<'a>(&'a self, event: &'a HookEvent) -> BoxFut<'a, bool>;

    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>>;

    fn report_activation_error(&self, error: &HandlerError);

    fn report_flush_error(&self, error: &PendingContextError);
}

/// Run the deferred-materialization boundary before normal activity processing.
pub fn flush_deferred_session_materialization<'a>(
    _cx: &'a dyn DeferredMaterialization,
    _event: &'a mut HookEvent,
    _deadline: Instant,
    _grok: &'a dyn GrokPendingContext,
) -> BoxFut<'a, Option<HookResponse>> {
    Box::pin(async { None })
}
