use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::{ContextPart, HookEvent};
use uuid::Uuid;

use super::{MaterializedActivation, handler, synthetic_session_start};
use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::front_door::hook_runtime::policy::SessionActivation;
use crate::hook_preparation::SessionStartDefinitionActivation;

/// Applies the installed definition when an admitted local session materializes.
pub struct HubMaterializedActivation {
    definition: SessionStartDefinitionActivation,
    hub_machine: Uuid,
}

impl HubMaterializedActivation {
    pub fn new(pool: Arc<Pool>, workspace: AgentWorkspaceBinding, hub_machine: Uuid) -> Self {
        Self {
            definition: SessionStartDefinitionActivation::new(pool, workspace, hub_machine),
            hub_machine,
        }
    }
}

impl MaterializedActivation for HubMaterializedActivation {
    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        session: &'a SessionRow,
        _transcript_path: Option<&'a str>,
    ) -> BoxFut<'a, Result<Vec<ContextPart>, HandlerError>> {
        Box::pin(async move {
            if session.machine_id == self.hub_machine {
                let start = synthetic_session_start(event, session);
                self.definition
                    .reconcile(
                        &start,
                        session.id,
                        Some(session.project_id),
                        Some(EpochScope::Local),
                    )
                    .await
                    .map_err(|error| handler(format!("{error:?}")))?;
            }
            Ok(Vec::new())
        })
    }
}
