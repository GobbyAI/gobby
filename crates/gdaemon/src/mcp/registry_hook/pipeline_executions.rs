use std::sync::Arc;

use futures_util::future::BoxFuture;
use gobby_core::postgres_pool::Pool;
use gobby_pipelines::mcp::executions::{
    ExecutionControl, ExecutionToolPorts, MachineOwners, PipelineExecutionTools, RunControlSlot,
};
use gobby_pipelines::runs::MachineOwner;
use uuid::Uuid;

use super::ServeDeps;
use crate::mcp::authority::machine_owner;

pub(super) fn family(deps: &mut ServeDeps<'_>) -> PipelineExecutionTools {
    let control = RunControlSlot::default();
    deps.services.insert(control.clone());
    PipelineExecutionTools::new(
        ExecutionToolPorts {
            pool: Arc::clone(&deps.pool),
            control: ExecutionControl::Deferred(control),
            owners: Arc::new(HubMachineOwners(Arc::clone(&deps.pool))),
        },
        Vec::new(),
    )
}

struct HubMachineOwners(Arc<Pool>);

impl MachineOwners for HubMachineOwners {
    fn owner(&self, user_id: Option<&str>) -> Arc<dyn MachineOwner> {
        Arc::new(BoundOwner {
            pool: Arc::clone(&self.0),
            user_id: user_id.map(str::to_owned),
        })
    }
}

struct BoundOwner {
    pool: Arc<Pool>,
    user_id: Option<String>,
}

impl MachineOwner for BoundOwner {
    fn require_owned(&self, machine_id: Uuid) -> BoxFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            let user = self.user_id.as_deref().ok_or("machine_not_owned")?;
            match machine_owner(&self.pool, &machine_id.to_string()).await {
                Some(owner) if owner == user => Ok(()),
                Some(_) => Err("machine_not_owned"),
                None => Err("machine_not_found"),
            }
        })
    }
}
