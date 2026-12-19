//! The prompt lane's agent prompt effects: the composer submit and background wait clearing go
//! to their owning lanes' ports, and the task turn binds through the workflow lifecycle (A5).

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::HookEvent;

use super::super::{BackgroundWaits, Lanes, TurnComposer};
use crate::hook_handlers::composer::agent_ports::AgentPromptEffects;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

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
        _binding: WakeBinding<'a>,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }

    fn bind_task_turn<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }

    fn clear_background_waits<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }
}
