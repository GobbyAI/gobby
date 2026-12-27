//! The one resolution of a hook's project, shared by the door's rule pass and the lanes' dispatch.

use std::sync::Arc;

use gobby_core::family::FamilyContext;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_ingress::cwd_marker_checkout::register_marker;
use gobby_ingress::project::{Resolution, resolve_hook_project};
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::event::HookEvent;
use uuid::Uuid;

use super::super::binding_reads::BindingReads;
use super::super::failures::undecided;
use super::super::{CwdMarkerCheckouts, failed, project_error, registration_error, unavailable};

/// The event's project, after its cwd marker's checkout is registered; `None` when the hook
/// names no project to evaluate in.
pub(in crate::front_door::hook_execution) async fn resolve_project(
    context: &FamilyContext,
    rows: &HookRows<'_>,
    pool: &Arc<Pool>,
    hub: Uuid,
    scope: EpochScope,
    event: &mut HookEvent,
) -> Result<Option<Uuid>, AdapterExecutionError> {
    let reads = BindingReads::new(rows, pool);
    let hub_machine = hub.to_string();
    let resolution = resolve_hook_project(event, scope, &hub_machine, &reads).await;
    reads.undecided()?;
    match resolution.map_err(|error| project_error(&error))? {
        Resolution::Skipped { .. } => Ok(None),
        Resolution::Project { id, marker, .. } => {
            // Only a hub cwd marker carries one: Python registers its checkout inside
            // resolution (project_context.py:65), on the hub's own machine id.
            if let Some(marker) = marker {
                let writer = context
                    .extension::<CwdMarkerCheckouts>()
                    .ok_or_else(|| unavailable("no checkout registration port is bound"))?;
                FenceCapture::cut(register_marker(writer.0.as_ref(), hub, &marker))
                    .await
                    .map_err(|passed| undecided(passed.to_string()))?
                    .map_err(|refusal| registration_error(&refusal))?;
            }
            Uuid::parse_str(&id)
                .map(Some)
                .map_err(|_| failed(format!("invalid hook project id: {id}")))
        }
    }
}
