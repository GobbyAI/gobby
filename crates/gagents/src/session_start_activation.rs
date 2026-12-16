//! The Agents owner entry for activation after a locally admitted SessionStart.

use gobby_core::postgres_pool::Pool;
use gobby_workflows::event::SessionSource;
use uuid::Uuid;

use crate::activation::{ActivationError, ActivationOutcome};
use crate::workspaces::definition_binding::DefinitionWorkspaceBinding;

/// Local hook admission supplies these values independently of event payload fields.
#[derive(Clone, Copy, Debug)]
pub struct VerifiedSessionStartActivation {
    pub session_id: Uuid,
    pub project_id: Option<Uuid>,
    pub machine_id: Uuid,
    pub source: SessionSource,
}

/// Reconcile the definition of the admitted session. `None` permits the unbound fallback.
pub async fn reconcile_session_start_activation<B: DefinitionWorkspaceBinding>(
    _pool: &Pool,
    _binding: &B,
    _input: VerifiedSessionStartActivation,
) -> Result<Option<ActivationOutcome>, ActivationError> {
    Ok(Some(ActivationOutcome::Held {
        status: "session_start_unavailable",
        current: None,
    }))
}
