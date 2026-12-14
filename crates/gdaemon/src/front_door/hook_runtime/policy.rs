//! The native rule pass the hook door runs, composed from the hub's services. The seams in
//! [`PolicySeams`] have no production owner yet; the caller supplies them.

use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use gobby_sessions::SessionServices;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::compiled::HubRuleSource;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::eval_context::ProjectRecord;
use gobby_workflows::engine::hub_enforcement::{
    HubToolEnforcement, RunTermination, ToolRegistrations,
};
use gobby_workflows::engine::lifecycle::{
    HubActiveStepRead, NativeLifecycle, ProcessIdentity, ProxyHooks,
};
use gobby_workflows::engine::native_driver::{
    BaseMergeBranches, BlockAuditRow, ClaimMerge, DefinitionReads, DriverStore, HubDriverStore,
    NativeRuleDriver,
};
use gobby_workflows::engine::observers::{NativeObservers, ObserverReads};
use gobby_workflows::engine::pass::HelperHost;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::super::hook_execution::{HookExecution, RulePass};
use crate::mcp::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};

/// The rule pass's collaborators that no production owner provides yet.
pub struct PolicySeams {
    pub proxies: Arc<dyn ProxyHooks>,
    pub observer_reads: Arc<dyn ObserverReads>,
    pub registrations: Arc<dyn ToolRegistrations>,
    pub helpers: Arc<dyn HelperHost>,
    pub definitions: DefinitionReads,
    pub runs: Arc<dyn RunTermination>,
    pub pending_tool_contexts: Arc<dyn PendingToolContexts>,
}

/// Whether a hook already holds a pending tool context for a gateway call
/// (`has_pending_tool_context`, workflows/tool_context.py:225-241).
pub trait PendingToolContexts: Send + Sync {
    /// Whether session `session_id` of `source` holds a pending context for the call `data`.
    fn has_pending<'a>(
        &'a self,
        source: SessionSource,
        session_id: Uuid,
        data: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<bool, DriverError>>;
}

/// The hook door's rule pass and the MCP gateway's pre-dispatch policy, over one driver.
pub struct RulePasses {
    pub hook: RulePass,
    pub gateway: Arc<dyn PreDispatch>,
}

/// The rule passes over the hub at `pool`, reading projects as the hub machine `hub` sees
/// them. Build them once: the driver orders each session's passes.
pub fn rule_pass(pool: Arc<Pool>, hub: Uuid, seams: PolicySeams) -> RulePasses {
    let PolicySeams {
        proxies,
        observer_reads,
        registrations,
        helpers,
        definitions,
        runs,
        pending_tool_contexts: _,
    } = seams;
    let enforcement = HubToolEnforcement::new(
        Arc::clone(&pool),
        helpers,
        registrations,
        Arc::clone(&definitions),
        runs,
    );
    let lifecycle = NativeLifecycle::new(
        Arc::new(NativeObservers::new(observer_reads)),
        Arc::new(enforcement),
        proxies,
        Arc::new(EngineProcess),
    )
    .with_active_step_read(Arc::new(HubActiveStepRead::new(Arc::clone(&pool))));
    let driver = NativeRuleDriver::new(
        HubRuleSource::new(Arc::clone(&pool)),
        HubStore { pool, hub },
        definitions,
        Arc::new(lifecycle),
    );
    RulePasses {
        hook: RulePass {
            driver: Arc::new(driver),
            tool_classes: ToolClassPolicy::default(),
        },
        gateway: Arc::new(GatewayPolicy),
    }
}

/// The gateway's pre-dispatch policy.
struct GatewayPolicy;

impl PreDispatch for GatewayPolicy {
    fn deadline(&self) -> Duration {
        Duration::ZERO
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Err(PolicyError::Unavailable) })
    }
}

/// The hook door's adapter execution over `context`.
pub fn adapter_execution(context: FamilyContext) -> AdapterExecutionPort {
    AdapterExecutionPort(Arc::new(HookExecution::new(context)))
}

/// The session status sink the hook door writes through: `None` without a hub pool.
pub fn status_sink(context: &FamilyContext) -> Option<StatusSink> {
    SessionServices::from_context(context).map(|services| services.sink())
}

/// This engine process's token for the edit and write marks it records
/// (`ENGINE_PROCESS_TOKEN`, workflows/engine/event_utils.py:159).
struct EngineProcess;

static ENGINE_PROCESS_TOKEN: LazyLock<String> =
    LazyLock::new(|| Uuid::new_v4().simple().to_string());

impl ProcessIdentity for EngineProcess {
    fn token(&self) -> String {
        ENGINE_PROCESS_TOKEN.clone()
    }
}

/// The hub driver store over an owned pool, naming the hub machine for project reads.
struct HubStore {
    pool: Arc<Pool>,
    hub: Uuid,
}

impl HubStore {
    fn store(&self) -> HubDriverStore<'_> {
        HubDriverStore::new(&self.pool).with_machine_id(self.hub)
    }
}

impl DriverStore for HubStore {
    fn base_merge_branches<'a>(
        &'a self,
        session_id: Uuid,
        project_id: Uuid,
        checkout_root: &'a Path,
    ) -> BoxFut<'a, Option<BaseMergeBranches>> {
        Box::pin(async move {
            self.store()
                .base_merge_branches(session_id, project_id, checkout_root)
                .await
        })
    }

    fn project(&self, project_id: Uuid) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        Box::pin(async move { self.store().project(project_id).await })
    }

    fn target_task_commit_presence(
        &self,
        project_id: Uuid,
        task_id: Uuid,
    ) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        Box::pin(async move {
            self.store()
                .target_task_commit_presence(project_id, task_id)
                .await
        })
    }

    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(async move { self.store().load(session_id).await })
    }

    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move { self.store().merge(session_id, changes, claims).await })
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.store().audit(session_id, step, tool_name, rows).await })
    }
}
