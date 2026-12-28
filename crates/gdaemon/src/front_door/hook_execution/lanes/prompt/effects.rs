//! The prompt lane's agent prompt effects: the composer submit and background wait clearing go
//! to their owning lanes' ports, and the task turn binds through the workflow lifecycle (A5).

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::engine::observers::task_bindings::{
    AdmittedSession, BindingStart, begin_turn,
};
use gobby_workflows::event::HookEvent;

use super::super::{BackgroundWaits, Lanes, TurnComposer};
use crate::hook_handlers::composer::agent_ports::AgentPromptEffects;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::event_time;

/// The agent prompt effects for one delivery, borrowed from the lanes context.
pub struct PromptEffects<'a> {
    pub pool: &'a Pool,
    pub turns: &'a dyn TurnComposer,
    pub waits: &'a dyn BackgroundWaits,
}

/// The prompt effects over the lanes context's pool and cross-lane ports.
pub fn effects(lanes: &Lanes) -> PromptEffects<'_> {
    PromptEffects {
        pool: &lanes.handles().pool,
        turns: lanes.turns(),
        waits: lanes.background_waits(),
    }
}

impl AgentPromptEffects for PromptEffects<'_> {
    fn composer_submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            self.turns
                .submitted(binding, event_time(event))
                .await
                .map_err(|_| failed("Composer submit could not be recorded"))
        })
    }

    /// Without a checkout snapshot or its selected task, or once the session no longer matches
    /// its admission, the turn writes nothing and the prompt continues
    /// (py hooks/event_handlers/_agent.py).
    fn bind_task_turn<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let admitted = AdmittedSession {
                session_id: binding.session,
                execution_machine_id: binding.scope.machine_id,
                project_id: binding.scope.project_id,
                source: binding.source,
                external_id: binding.external_id,
            };
            let outcome = begin_turn(self.pool, admitted, event)
                .await
                .map_err(|_| failed("Task turn could not be bound"))?;
            let reason = match outcome {
                BindingStart::Accepted => return Ok(()),
                BindingStart::CheckoutSnapshotUnavailable => "checkout snapshot unavailable",
                BindingStart::MissingSelectedTask(_) => "selected task missing",
                BindingStart::StaleNativeAgents(_) => "stale native agents",
            };
            tracing::warn!(session_id = %binding.session, reason, "Task turn was not bound");
            Ok(())
        })
    }

    fn clear_background_waits<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.waits.clear(binding)
    }
}

/// The texts name no payload, SQL or store error.
fn failed(message: &str) -> HandlerError {
    HandlerError::Handler {
        message: message.to_owned(),
    }
}
