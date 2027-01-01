//! The native tools the gateway dispatches to: the composed registry, each tool's compiled
//! backend, the caller-session resolver, the post-dispatch hook and the lease writer.

use std::sync::Arc;

use gobby_core::mcp::ToolRegistry;

use super::dispatch::{NoPostDispatch, PostDispatch};
use super::external::{ExternalBackend, WorkerInventorySnapshot, WorkerInventoryUnavailable};
use super::intercept::CallerSessions;
use super::leases::Leases;
use super::proxy_backend::ProxyBackend;
use super::routing::BackendTable;

/// What the gateway dispatches to natively: the composed registry, each tool's compiled
/// backend with the bound policy, the caller-session resolver, the post-dispatch hook and
/// the lease writer of native schema lookups.
pub struct NativeTools {
    registry: ToolRegistry,
    table: BackendTable,
    sessions: Arc<dyn CallerSessions>,
    post_dispatch: Arc<dyn PostDispatch>,
    leases: Option<Arc<Leases>>,
    proxy: Option<Arc<ProxyBackend>>,
    machine: Option<String>,
    external: Option<Arc<ExternalBackend>>,
    pub(super) compare: Option<super::compare::CompareBackend>,
}

impl NativeTools {
    /// Supplies the external backend explicitly. The default has no native external backend.
    pub fn with_external(mut self, backend: Arc<ExternalBackend>) -> Self {
        self.external = Some(backend);
        self
    }

    pub(super) fn external(&self) -> Option<&Arc<ExternalBackend>> {
        self.external.as_ref()
    }

    pub(super) fn external_for(&self, server: &str) -> Option<&Arc<ExternalBackend>> {
        let target = self.internal_alias(server);
        self.external.as_ref().filter(|backend| {
            !self
                .registry
                .servers()
                .any(|(name, _)| name == server || name == target)
                && backend.owns_external_namespace(target)
                && (server == target || backend.owns_external_namespace(server))
        })
    }

    pub(super) fn is_internal_server(&self, server: &str) -> bool {
        let target = self.internal_alias(server);
        self.registry
            .servers()
            .any(|(name, _)| name == server || name == target)
            || self.worker_inventory().is_some_and(|inventory| {
                inventory.contains_key(server) || inventory.contains_key(target)
            })
    }

    pub(super) fn internal_alias<'a>(&'a self, server: &'a str) -> &'a str {
        self.table.aliases().target(server).unwrap_or(server)
    }

    pub(crate) fn worker_inventory(
        &self,
    ) -> Option<Arc<crate::lifecycle::worker_ops::McpInventory>> {
        self.external()
            .and_then(|backend| backend.worker_inventory())
    }

    pub(crate) fn worker_inventory_snapshot(
        &self,
    ) -> Result<WorkerInventorySnapshot, WorkerInventoryUnavailable> {
        match &self.external {
            Some(backend) => backend.worker_inventory_snapshot(),
            None => Ok(WorkerInventorySnapshot::default()),
        }
    }

    pub(super) fn has_worker_tool(&self, server: &str, tool: &str) -> bool {
        self.worker_inventory().is_some_and(|inventory| {
            inventory
                .get(self.internal_alias(server))
                .is_some_and(|tools| tools.contains_key(tool))
        })
    }

    /// Native tools over `registry`, routed by `table`, with caller sessions resolved by
    /// `sessions` and the post-dispatch hook that does nothing.
    pub fn new(
        registry: ToolRegistry,
        table: BackendTable,
        sessions: Arc<dyn CallerSessions>,
    ) -> Self {
        Self {
            registry,
            table,
            sessions,
            post_dispatch: Arc::new(NoPostDispatch),
            leases: None,
            proxy: None,
            machine: None,
            external: None,
            compare: None,
        }
    }

    /// These tools with `machine`, this daemon's own machine id, given to every handler as
    /// `ToolContext::machine_id`. Without one a handler that needs it reads or refuses.
    pub fn with_machine(mut self, machine: Option<String>) -> Self {
        self.machine = machine;
        self
    }

    /// This daemon's machine id, when one is bound.
    pub fn machine(&self) -> Option<&str> {
        self.machine.as_deref()
    }

    /// Binds Compare for a table explicitly constructed with Compare entries.
    pub fn with_compare(mut self, backend: super::compare::CompareBackend) -> Self {
        self.compare = Some(backend);
        self
    }

    /// These tools with every call whose decided target is not Native dispatched by
    /// `backend`. Without one, such a call relays whole.
    pub fn with_proxy(mut self, backend: Arc<ProxyBackend>) -> Self {
        self.proxy = Some(backend);
        self
    }

    /// The Proxy backend, when one is bound.
    pub fn proxy(&self) -> Option<&Arc<ProxyBackend>> {
        self.proxy.as_ref()
    }

    /// These tools with `hook` called once after every native dispatch.
    pub fn with_post_dispatch(mut self, hook: Arc<dyn PostDispatch>) -> Self {
        self.post_dispatch = hook;
        self
    }

    /// These tools with the leases of native schema lookups recorded by `leases`.
    pub fn with_leases(mut self, leases: Arc<Leases>) -> Self {
        self.leases = Some(leases);
        self
    }

    /// The lease writer of native schema lookups, when one is bound.
    pub fn leases(&self) -> Option<&Arc<Leases>> {
        self.leases.as_ref()
    }

    /// The composed registry native dispatch calls into.
    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// Each tool's compiled backend.
    pub fn table(&self) -> &BackendTable {
        &self.table
    }

    /// The caller-session resolver.
    pub fn sessions(&self) -> &Arc<dyn CallerSessions> {
        &self.sessions
    }

    /// The post-dispatch hook every native dispatch runs.
    pub fn post_dispatch(&self) -> &Arc<dyn PostDispatch> {
        &self.post_dispatch
    }
}
