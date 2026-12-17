use std::path::Path;
use std::sync::Arc;

use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::Pool;
use gobby_terminals::{
    SpawnOwners, WorkspaceOpService, WorkspaceOps, WorkspaceRead, WorkspaceReadPorts,
    WorkspaceReadStore, WorkspaceReadSweeper, ws::TerminalHandle,
};
use tokio::sync::RwLock;

use crate::lifecycle::worker_ops::WorkerOps;
use crate::websocket::broker::BroadcastBroker;

use super::{owners::CoexistingOwners, read_service::ReadService};

/// Workspace routing moves as a pair, independently of terminal routing.
#[derive(Clone, Copy)]
pub(crate) struct WorkspaceRoutes {
    pub(crate) ws: RouteBackend,
    pub(crate) mcp: RouteBackend,
}

impl Default for WorkspaceRoutes {
    fn default() -> Self {
        Self {
            ws: RouteBackend::Proxy,
            mcp: RouteBackend::Proxy,
        }
    }
}

impl WorkspaceRoutes {
    pub(crate) fn install_reads(
        self,
        extensions: &mut Extensions,
        pool: Arc<Pool>,
        home: &Path,
        python: WorkerOps,
        broker: BroadcastBroker,
    ) {
        let Some(native) = extensions.get::<SpawnOccupancy>() else {
            return;
        };
        if !matches!(native.holds_all(&[]), Ok(true)) {
            return;
        }
        let terminal = extensions.get::<TerminalHandle>();
        self.install(
            extensions,
            Arc::clone(&pool),
            CoexistingOwners { python, native },
            |sweeper, fence| {
                let machine = gobby_core::machine::read_machine_id_from_home(home)
                    .ok()?
                    .parse()
                    .ok()?;
                Some(Arc::new(ReadService {
                    store: WorkspaceReadStore::new(pool, machine),
                    sweeper,
                    terminal: terminal?,
                    broker,
                    fence,
                }))
            },
        );
    }

    /// Install both claim-enabling extensions from a single service and sweeper.
    pub(crate) fn install<O, S>(
        self,
        extensions: &mut Extensions,
        pool: Arc<Pool>,
        owners: O,
        service: impl FnOnce(WorkspaceReadSweeper<O>, Arc<RwLock<()>>) -> Option<Arc<S>>,
    ) where
        O: SpawnOwners,
        S: WorkspaceReadPorts + WorkspaceOpService,
    {
        let Some(sweeper) = WorkspaceReadSweeper::bind(
            pool,
            owners,
            matches!(self.ws, RouteBackend::Native),
            matches!(self.mcp, RouteBackend::Native),
        ) else {
            return;
        };
        let fence = Arc::new(RwLock::new(()));
        let Some(service) = service(sweeper, Arc::clone(&fence)) else {
            return;
        };
        extensions.insert(WorkspaceRead::with_fence(service.clone(), fence));
        extensions.insert(WorkspaceOps::new(service));
    }
}
