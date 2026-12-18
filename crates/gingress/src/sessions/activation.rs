//! Deferred session activation boundary for admitted deliveries.

use std::time::Instant;

use gobby_core::route_family::BoxFut;
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::engine::driver::SessionBinding;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::Value;

use crate::adapters::context_delivery::{
    ADDITIONAL_CONTEXT_LIMIT, render_staged_context, split_context_piece,
};
use crate::adapters::degradation::ContextError;
use crate::handlers::agent::grok_pending::{
    paging::{PreparedFlush, prepare_flush},
    state::PendingState,
};
use crate::seams::{GrokPendingContext, HandlerError, PendingContextError};

#[cfg(test)]
mod tests;

/// Prepare queued context for an allowed Grok tool response after session materialization.
/// The caller persists the queued pages and acknowledges represented components on receipt.
pub fn prepare_deferred_grok_pretool_flush(
    event: &HookEvent,
    response: &HookResponse,
    state: &mut PendingState,
) -> Result<Option<PreparedFlush>, ContextError> {
    if event.source != SessionSource::Grok
        || event.event_type != HookEventType::BeforeTool
        || matches!(response.decision, HookDecision::Block | HookDecision::Deny)
        || response.permission_decision == Some(PermissionDecision::Deny)
    {
        return Ok(None);
    }
    prepare_flush(
        state,
        ADDITIONAL_CONTEXT_LIMIT,
        split_context_piece,
        |pieces, queued_after, limit| {
            let delivery = render_staged_context(pieces, queued_after, limit)?;
            Ok((delivery.text, delivery.shipped_ids))
        },
    )
}

/// Owner operations for deferred activation; the admitted manager retains authority.
pub trait DeferredMaterialization: Send + Sync {
    fn has_deferred_help_activation<'a>(&'a self, event: &'a HookEvent) -> BoxFut<'a, bool>;

    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        binding: Option<&'a SessionBinding>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>>;

    fn report_activation_error(&self, error: &HandlerError);

    fn report_flush_error(&self, error: &PendingContextError);
}

/// Explicit dormant binding. No deferred activation service is available.
pub struct UnboundDeferredMaterialization;

impl DeferredMaterialization for UnboundDeferredMaterialization {
    fn has_deferred_help_activation<'a>(&'a self, _event: &'a HookEvent) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }

    fn activate<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _binding: Option<&'a SessionBinding>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>> {
        Box::pin(async {
            Err(HandlerError::SeamUnavailable {
                message: "deferred materialization service".into(),
            })
        })
    }

    fn report_activation_error(&self, _error: &HandlerError) {}

    fn report_flush_error(&self, _error: &PendingContextError) {}
}

/// Run the deferred-materialization boundary before normal activity processing.
/// Only an ordinary handler failure becomes a diagnostic response; unavailable
/// services and admission failures remain typed failures for the manager.
pub fn flush_deferred_session_materialization<'a>(
    cx: &'a dyn DeferredMaterialization,
    event: &'a mut HookEvent,
    binding: Option<&'a SessionBinding>,
    deadline: Instant,
    grok: &'a dyn GrokPendingContext,
) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>> {
    Box::pin(async move {
        const MATERIALIZED: &str = "_session_just_materialized";
        let just_materialized = event.metadata.remove(MATERIALIZED) == Some(Value::Bool(true));
        if !just_materialized && !cx.has_deferred_help_activation(event).await {
            return Ok(None);
        }

        let response = match cx.activate(event, binding, deadline).await {
            Ok(response) => response,
            Err(error) => {
                cx.report_activation_error(&error);
                return match error {
                    HandlerError::Handler { message } => Ok(Some(HookResponse {
                        reason: Some(format!("Handler error: {message}")),
                        ..Default::default()
                    })),
                    HandlerError::Ingress { .. } | HandlerError::SeamUnavailable { .. } => {
                        Err(error)
                    }
                };
            }
        };

        if event.source == SessionSource::Grok {
            event
                .metadata
                .insert(MATERIALIZED.into(), Value::Bool(true));
        }
        if let Some(mut response) = response {
            if let Err(error) = grok.flush_response(event, &mut response).await {
                cx.report_flush_error(&error);
            }
            event.metadata.remove(MATERIALIZED);
            return Ok(Some(response));
        }
        Ok(None)
    })
}
