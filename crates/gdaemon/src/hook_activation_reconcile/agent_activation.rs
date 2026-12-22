//! The production [`DefaultAgentActivation`]: gagents' session-start activation, the call
//! [`crate::hook_preparation::SessionStartDefinitionActivation`] makes, so the reconcile body
//! and the SessionStart definition activation read one outcome the same way.

use std::sync::Arc;

use gobby_agents::activation::{ActivationError, ActivationOutcome};
use gobby_agents::session_start_activation::{
    VerifiedSessionStartActivation, reconcile_session_start_activation_until,
};
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};

use super::{DefaultAgentActivation, SessionStartActivation, VerifiedSessionStart};
use crate::agent_workspaces::AgentWorkspaceBinding;

/// [`DefaultAgentActivation`] over the armed serve pool and the hub's agent workspace binding.
pub struct DefinitionAgentActivation {
    pool: Arc<Pool>,
    workspace: AgentWorkspaceBinding,
}

impl DefinitionAgentActivation {
    pub fn new(pool: Arc<Pool>, workspace: AgentWorkspaceBinding) -> Self {
        Self { pool, workspace }
    }
}

impl DefaultAgentActivation for DefinitionAgentActivation {
    fn activate(
        &self,
        start: VerifiedSessionStart,
        deadline: tokio::time::Instant,
    ) -> BoxFut<'_, Result<SessionStartActivation, ActivationError>> {
        Box::pin(async move {
            let input = VerifiedSessionStartActivation {
                session_id: start.session_id,
                project_id: start.project_id,
                machine_id: start.machine_id,
                source: start.source,
            };
            reconcile_session_start_activation_until(&self.pool, &self.workspace, input, deadline)
                .await
                .map(answer)
        })
    }
}

/// The owner's outcome as the reconcile body reads it. No outcome means durable state names
/// no identity to bind.
fn answer(outcome: Option<ActivationOutcome>) -> SessionStartActivation {
    match outcome {
        Some(ActivationOutcome::Applied { .. }) => SessionStartActivation::Applied,
        Some(ActivationOutcome::Held { .. }) => SessionStartActivation::Held,
        None => SessionStartActivation::Unbound,
    }
}

#[cfg(test)]
#[path = "agent_activation/tests.rs"]
mod tests;
