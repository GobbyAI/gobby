//! The native rule pass the hook door runs, composed from the hub's services. The seams in
//! [`PolicySeams`] have no production owner yet; the caller supplies them.

use std::sync::Arc;

use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{AdapterExecutionPort, UnboundAdapterExecution};
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::driver::{DriverError, DriverInput, DriverOutcome, RuleDriver};
use gobby_workflows::engine::hub_enforcement::{RunTermination, ToolRegistrations};
use gobby_workflows::engine::lifecycle::ProxyHooks;
use gobby_workflows::engine::native_driver::DefinitionReads;
use gobby_workflows::engine::observers::ObserverReads;
use gobby_workflows::engine::pass::HelperHost;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use uuid::Uuid;

use super::super::hook_execution::RulePass;

/// The rule pass's collaborators that no production owner provides yet.
pub struct PolicySeams {
    pub proxies: Arc<dyn ProxyHooks>,
    pub observer_reads: Arc<dyn ObserverReads>,
    pub registrations: Arc<dyn ToolRegistrations>,
    pub helpers: Arc<dyn HelperHost>,
    pub definitions: DefinitionReads,
    pub runs: Arc<dyn RunTermination>,
}

/// The rule pass over the hub at `pool`, reading projects as the hub machine `hub` sees them.
pub fn rule_pass(pool: Arc<Pool>, hub: Uuid, seams: PolicySeams) -> RulePass {
    let _ = (pool, hub, seams);
    RulePass {
        driver: Arc::new(Unbuilt),
        tool_classes: ToolClassPolicy::default(),
    }
}

/// The hook door's adapter execution over `context`.
pub fn adapter_execution(context: FamilyContext) -> AdapterExecutionPort {
    let _ = context;
    AdapterExecutionPort(Arc::new(UnboundAdapterExecution))
}

/// The session status sink the hook door writes through.
pub fn status_sink(context: &FamilyContext) -> Option<StatusSink> {
    let _ = context;
    None
}

struct Unbuilt;

impl RuleDriver for Unbuilt {
    fn evaluate<'a>(
        &'a self,
        _input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async { Err(DriverError::SeamUnavailable) })
    }

    fn outcome_snapshot(&self) -> gobby_workflows::engine::driver::OutcomeSnapshot {
        gobby_workflows::engine::driver::OutcomeSnapshot::new()
    }
}
