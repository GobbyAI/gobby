//! The production [`DefaultAgentActivation`]: gagents' session-start activation, the call
//! [`crate::hook_preparation::SessionStartDefinitionActivation`] makes, so the reconcile body
//! and the SessionStart definition activation read one outcome the same way.

use std::sync::Arc;

use gobby_agents::activation::{ActivationError, ActivationOutcome};
use gobby_agents::session_start_activation::{
    VerifiedSessionStartActivation, reconcile_session_start_activation_until,
};
use gobby_core::{
    postgres_pool::Pool, route_family::BoxFut, session_variables::SessionVariableError,
};
use gobby_templates::FencedReadError;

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
            let result = reconcile_session_start_activation_until(
                &self.pool,
                &self.workspace,
                input,
                deadline,
            )
            .await;
            // The reconcile body treats both alike, so only this line tells them apart.
            match &result {
                Ok(Some(ActivationOutcome::Held { status, .. })) => {
                    tracing::warn!(session_id = %start.session_id, status, "Session activation held");
                }
                Err(error) => {
                    let kind = error_kind(error);
                    tracing::warn!(session_id = %start.session_id, kind, "Session activation failed");
                }
                Ok(_) => {}
            }
            result.map(answer)
        })
    }
}

/// The error's kind alone: its text may carry stored values.
fn error_kind(error: &ActivationError) -> &'static str {
    match error {
        ActivationError::Variables(SessionVariableError::Transaction(_)) => "transaction",
        ActivationError::Variables(SessionVariableError::Decode(_)) => "variables_decode",
        ActivationError::Variables(SessionVariableError::Undeclared(_)) => "variables_undeclared",
        ActivationError::Definition(FencedReadError::Busy) => "definition_busy",
        ActivationError::Definition(FencedReadError::Failed) => "definition_read",
        ActivationError::Definition(FencedReadError::Invalid) => "definition_invalid",
        ActivationError::DefinitionPin(_) => "definition_pin",
        ActivationError::DefinitionConfig(_) => "definition_config",
        ActivationError::Rows(_) => "rows",
        ActivationError::Changes(_) => "changes",
        ActivationError::Workspace(_) => "workspace",
        ActivationError::WorkspaceRollback { .. } => "workspace_rollback",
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
