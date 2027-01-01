use std::sync::Arc;

use gobby_core::{mcp::ToolRegistry, postgres_pool::Pool};
use tokio::{net::UnixStream, sync::watch};

use crate::lifecycle::{
    worker_exchange::ExchangeDriver,
    worker_ops::{McpInventory, WorkerOpClient, WorkerOps, tests::mcp_inventory_worker},
};

use super::{
    caller_sessions::HubCallerSessions,
    external::ExternalBackend,
    native_tools::NativeTools,
    preflight::{Preflight, WorkerHandle},
    routing::BackendTable,
};

pub(crate) struct Catalog {
    pub(crate) tools: Arc<NativeTools>,
    attached: watch::Sender<Option<WorkerOpClient>>,
    _home: tempfile::TempDir,
}

impl Catalog {
    pub(crate) fn new(pool: Arc<Pool>) -> anyhow::Result<Self> {
        let (attached, inventory) = watch::channel(None);
        let worker: WorkerHandle = WorkerHandle::new(watch::channel(None).1);
        let home = tempfile::tempdir()?;
        let external = ExternalBackend::new(
            Arc::clone(&pool),
            home.path(),
            Default::default(),
            Arc::new(Preflight::new(worker)),
        )
        .with_worker_inventory(WorkerOps::new(inventory));
        let registry = ToolRegistry::new(vec![])?;
        let table = BackendTable::compiled_default(&registry);
        let tools = NativeTools::new(registry, table, Arc::new(HubCallerSessions::new(pool)))
            .with_external(Arc::new(external));
        Ok(Self {
            tools: Arc::new(tools),
            attached,
            _home: home,
        })
    }

    pub(crate) fn attach(
        &self,
        generation: u64,
        inventory: McpInventory,
    ) -> anyhow::Result<(ExchangeDriver, UnixStream)> {
        let (client, driver, peer) = mcp_inventory_worker(generation, inventory)?;
        self.attached.send_replace(Some(client));
        Ok((driver, peer))
    }
}
