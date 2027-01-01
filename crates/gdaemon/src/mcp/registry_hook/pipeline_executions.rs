use std::sync::Arc;

use futures_util::future::BoxFuture;
use gobby_core::mcp::ToolFamily;
use gobby_core::postgres_pool::Pool;
use gobby_pipelines::mcp::PipelineDefinitionTools;
use gobby_pipelines::mcp::executions::{
    ExecutionControl, ExecutionToolPorts, MachineOwners, PipelineExecutionTools, RunControlSlot,
};
use gobby_pipelines::resolve::{DiscoveredPipeline, discover};
use gobby_pipelines::runs::MachineOwner;
use gobby_pipelines::store::{ListDefinitions, PipelineStore};
use uuid::Uuid;

use super::ServeDeps;
use crate::mcp::authority::machine_owner;
use crate::mcp::routing::ToolKey;

pub(crate) struct StartupDefinitions(Vec<DiscoveredPipeline>);

impl StartupDefinitions {
    pub(crate) async fn load(pool: &Arc<Pool>) -> anyhow::Result<Self> {
        let rows = PipelineStore::from_shared_pool(Arc::clone(pool))
            .list(ListDefinitions {
                enabled: Some(true),
                ..ListDefinitions::default()
            })
            .await?;
        Ok(Self(discover(&rows, None)))
    }
}

pub(crate) struct NativeKeys(pub(crate) Vec<ToolKey>);

pub(super) fn families(deps: &mut ServeDeps<'_>) -> [Box<dyn ToolFamily>; 2] {
    let startup = deps.services.get::<StartupDefinitions>();
    let definitions = PipelineDefinitionTools::new(Arc::new(PipelineStore::from_shared_pool(
        Arc::clone(&deps.pool),
    )));
    let control = RunControlSlot::default();
    deps.services.insert(control.clone());
    let executions = PipelineExecutionTools::new(
        ExecutionToolPorts {
            pool: Arc::clone(&deps.pool),
            control: ExecutionControl::Deferred(control),
            owners: Arc::new(HubMachineOwners(Arc::clone(&deps.pool))),
        },
        startup
            .as_ref()
            .map_or_else(Vec::new, |snapshot| snapshot.0.clone()),
    );
    if startup.is_some() {
        let keys = [definitions.server(), executions.server()]
            .iter()
            .flat_map(|server| server.tool_keys())
            .map(|(server, tool)| ToolKey::new(server, tool))
            .collect();
        deps.services.insert(NativeKeys(keys));
    }
    [Box::new(definitions), Box::new(executions)]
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
