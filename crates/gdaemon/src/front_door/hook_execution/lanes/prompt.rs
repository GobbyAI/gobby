//! The prompt lane: the help-prompt rule bypass, first-turn server name suggestions, agent
//! instructions and the agent prompt effects. Server name suggestions are unbound: they are
//! unavailable, as discovery answers today.

mod bypass;
pub(super) mod catalog;
pub(super) mod effects;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_ingress::handlers::agent::skill_hint::{InstalledSkillTriggers, SkillHintSource};
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::seams::HandlerError;
use uuid::Uuid;

use self::bypass::HelpBypass;
use super::{LaneHandles, PromptPorts, ServerNameSuggestions};
use crate::hook_deferred_activation::agent_instructions::HubAgentInstructions;

pub(super) fn ports(handles: &LaneHandles) -> PromptPorts {
    PromptPorts {
        rule_bypass: Arc::new(HelpBypass::new(Arc::clone(&handles.pool))),
        server_names: Arc::new(UnboundPrompt),
        agent_instructions: Arc::new(HubAgentInstructions::new(Arc::clone(&handles.pool))),
        skill_hints: Arc::new(UnboundSkillHints),
    }
}

/// Skill hints before the installed source is bound: no skill is listed and no hint renders.
struct UnboundSkillHints;

impl SkillHintSource for UnboundSkillHints {
    fn installed_skills(
        &self,
        _project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<InstalledSkillTriggers>, HandlerError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn render_hint<'a>(
        &'a self,
        _project: Option<Uuid>,
        _skill_name: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>> {
        Box::pin(async {
            Err(HandlerError::Handler {
                message: "skill hints are not bound".into(),
            })
        })
    }
}

struct UnboundPrompt;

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
