//! The prompt lane: the help-prompt rule bypass, first-turn server name suggestions, agent
//! instructions and the agent prompt effects. Unbound: no hook bypasses the rule pass,
//! suggestions are unavailable as discovery answers today, and agent instructions refuse as
//! unbound.

pub(super) mod effects;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::HookEvent;

use super::{LaneHandles, PromptPorts, RuleBypass, ServerNameSuggestions};
use crate::hook_deferred_activation::UnboundStep;

pub(super) fn ports(_handles: &LaneHandles) -> PromptPorts {
    PromptPorts {
        rule_bypass: Arc::new(UnboundPrompt),
        server_names: Arc::new(UnboundPrompt),
        agent_instructions: Arc::new(UnboundStep),
    }
}

struct UnboundPrompt;

impl RuleBypass for UnboundPrompt {
    fn bypass<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session: Option<&'a SessionRow>,
    ) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }
}

impl ServerNameSuggestions for UnboundPrompt {
    fn suggested_names(&self, _session: &str) -> Result<HashSet<String>, DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }

    fn stage_suggested_names(
        &self,
        _session: &str,
        _names: &[String],
    ) -> Result<(), DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }
}
