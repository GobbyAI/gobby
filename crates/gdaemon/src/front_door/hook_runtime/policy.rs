//! The dormant native rule pass, composed from the hub's services and the caller's policy seams.

mod lending;

use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Instant;

use gobby_core::family::FamilyContext;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::SessionAdmission;
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use gobby_ingress::pending_tool_context::PendingToolContexts as IngressPendingContexts;
use gobby_sessions::SessionServices;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_workflows::engine::compiled::HubRuleSource;
use gobby_workflows::engine::driver::{DriverError, RuleDriver};
use gobby_workflows::engine::eval_context::RuleConfig;
use gobby_workflows::engine::external_commands::RunCommandHost;
use gobby_workflows::engine::hub_enforcement::{
    HubToolEnforcement, RunTermination, ToolRegistrations,
};
use gobby_workflows::engine::lifecycle::{
    HubActiveStepRead, NativeLifecycle, ProcessIdentity, ProxyHooks,
};
use gobby_workflows::engine::native_driver::{NativeRuleDriver, OwnedHubDriverStore};
use gobby_workflows::engine::observers::NativeObservers;
use gobby_workflows::engine::pass::HelperHost;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use super::super::hook_execution::lanes::InlineMcpPort;
use super::super::hook_execution::{HookExecution, RulePass};
use super::allow_audit::{AllowAudit, AllowAuditSettings, AuditedDriver};
use super::gateway::GatewayPolicy;
use super::observer_host::{ComposedObserverReads, ObserverHost};
use super::path_host::{HubPathFacts, path_host};
use crate::hook_fact_reads::StopConfirmationModel;
use crate::hook_rule_queries::{HookRuleHost, step_helper_reads};
use crate::mcp::dispatch::{InstalledScope, PreDispatch};
use crate::mcp::registry_hook::NativeToolsSlot;
use lending::LendingDriver;

/// Inputs supplied by the caller when building the dormant rule pass.
pub struct PolicySeams {
    pub hub_paths: Option<HubPathFacts>,
    pub proxies: Arc<dyn ProxyHooks>,
    pub observer_host: ObserverHost,
    pub registrations: Arc<dyn RegisteredTools>,
    pub helpers: Arc<dyn HelperHost>,
    pub runs: Arc<dyn RunTermination>,
    pub pending_tool_contexts: Arc<dyn PendingToolContexts>,
    pub activation: Arc<dyn SessionActivation>,
    /// The served tools a rule's inline call runs on. The default, empty slot serves none.
    pub inline_tools: NativeToolsSlot,
    /// The composer states both passes read. `None` answers unavailable.
    pub composer: Option<Arc<tokio::sync::Mutex<ComposerLedger>>>,
}

/// The gateway's tool registrations as a rule pass reads them: each tool's `read_only` flag, and
/// the operator class its `terminal_control` flag declares. One handle answers both, so the two
/// classifications come from the same registry.
pub trait RegisteredTools: ToolRegistrations {
    /// The operator tools registered now.
    fn tool_classes(&self) -> ToolClassPolicy;
}

/// The repair of a session's durable activation state that runs ahead of its rule pass
/// (`reconcile_session_activation`, hooks/session_activation.py:112-129). It fails open: an
/// error is logged and the pass runs as if it had not been called.
pub trait SessionActivation: Send + Sync {
    /// Reconcile session `session_id` in `project` for `event`.
    /// `hook_scope` is available only for a verified hook delivery. A lock wait the reconcile
    /// starts under a step lock ends by `deadline`, and such a transaction dropped before it
    /// settles closes its connection, so an overrun leaves no backend queued on the lock.
    fn reconcile<'a>(
        &'a self,
        event: &'a HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        hook_scope: Option<EpochScope>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>>;
}

/// The reconcile with no owner bound: it changes nothing.
pub struct UnboundActivation;

impl SessionActivation for UnboundActivation {
    fn reconcile<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session_id: Uuid,
        _project: Option<Uuid>,
        _hook_scope: Option<EpochScope>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

/// The most runs `UnboundRunTermination` remembers having logged before it starts over.
const UNBOUND_RUNS_LOGGED: usize = 1024;

/// The run ender until TERM-HOST binds one (#26036). It fails closed: the refusal stands and is
/// stored, the run stays active, and each run gets one fixed log line that names only the run.
#[derive(Default)]
pub struct UnboundRunTermination {
    logged: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl RunTermination for UnboundRunTermination {
    fn fail<'a>(&'a self, run_id: &'a str, _error: &'a str) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let first = match self.logged.lock() {
                Ok(mut logged) => {
                    if logged.len() >= UNBOUND_RUNS_LOGGED {
                        logged.clear();
                    }
                    logged.insert(run_id.to_owned())
                }
                Err(_) => false,
            };
            if first {
                tracing::warn!(
                    target: "gobby.hooks",
                    run_id,
                    "agent run termination is not bound; the refusal stands"
                );
            }
            Err(DriverError::SeamUnavailable)
        })
    }
}

/// The hook door's run ender, which can be bound after the rule pass was built. Until then it is
/// [`UnboundRunTermination`].
#[derive(Clone, Default)]
pub struct RunTerminationSlot {
    bound: Arc<OnceLock<Arc<dyn RunTermination>>>,
    unbound: Arc<UnboundRunTermination>,
}

impl RunTerminationSlot {
    /// Binds the ender. The first fill stays; a later one changes nothing.
    pub fn fill(&self, ender: Arc<dyn RunTermination>) {
        // A second fill is refused by design, so its returned value carries nothing.
        let _ = self.bound.set(ender);
    }
}

impl RunTermination for RunTerminationSlot {
    fn fail<'a>(&'a self, run_id: &'a str, error: &'a str) -> BoxFut<'a, Result<(), DriverError>> {
        match self.bound.get() {
            Some(ender) => ender.fail(run_id, error),
            None => self.unbound.fail(run_id, error),
        }
    }
}

/// The pending tool contexts until the MCP gateway binds its reader. Only the gateway's
/// pre-dispatch policy asks, and every answer fails closed.
pub struct UnboundPendingContexts;

impl PendingToolContexts for UnboundPendingContexts {
    fn has_pending<'a>(
        &'a self,
        _source: SessionSource,
        _session_id: Uuid,
        _data: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<bool, DriverError>> {
        Box::pin(async { Err(DriverError::SeamUnavailable) })
    }
}

/// The share of a pass's remaining budget the reconcile may spend: one part in this many.
/// The pass keeps its own deadline, so a stalled reconcile cannot starve its decision.
const RECONCILE_SHARE: u32 = 4;

/// Reconcile session `session_id` ahead of the rule pass over `event`, on the events Python
/// reconciles (hook_manager.py:586, :628; result_handling.py:141). It fails open: an error,
/// an overrun of its share of the budget left before `deadline`, or no budget at all leaves
/// the pass as it was.
pub(crate) async fn reconcile_ahead(
    activation: &dyn SessionActivation,
    event: &HookEvent,
    session_id: Uuid,
    project: Option<Uuid>,
    hook_scope: Option<EpochScope>,
    deadline: Instant,
) {
    if !matches!(
        event.event_type,
        HookEventType::SessionStart | HookEventType::BeforeAgent | HookEventType::BeforeTool
    ) {
        return;
    }
    let budget = deadline.saturating_duration_since(Instant::now()) / RECONCILE_SHARE;
    if budget.is_zero() {
        return;
    }
    let until = Instant::now() + budget;
    match tokio::time::timeout(
        budget,
        activation.reconcile(event, session_id, project, hook_scope, until),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(_)) => tracing::warn!(%session_id, "Session activation reconcile failed open"),
        Err(_) => tracing::warn!(
            %session_id,
            "Session activation reconcile overran its budget and failed open"
        ),
    }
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
    native_after: Arc<GatewayPolicy>,
    /// The writer of both passes' allow audit lines. Its owner drains it at shutdown.
    pub allow_audit: AllowAudit,
    /// The per-session admission the gateway pass takes, shared with the hook door.
    pub admission: Arc<SessionAdmission>,
}

impl RulePasses {
    pub fn bind_gateway(&self, slot: &super::gateway_slot::GatewaySlot) {
        slot.fill_passes(Arc::clone(&self.gateway), self.native_after.clone());
    }

    pub fn direct_completion_count(
        &self,
        scope: gobby_ingress::pending_tool_context::ContextScope,
    ) -> usize {
        self.native_after
            .provider_contexts
            .direct_completion_count(scope)
    }
}

/// The rule passes over the hub at `pool`, reading projects as the hub machine `hub` sees
/// them and the rule config from the observer host's config epoch. Build them once: the
/// driver orders each session's passes.
pub fn rule_pass(pool: Arc<Pool>, hub: Uuid, seams: PolicySeams) -> RulePasses {
    let audit = AllowAuditSettings::from_values(&seams.observer_host.config.borrow().active_values);
    rule_pass_with_commands(pool, hub, seams, None, audit, None)
}

pub(super) fn rule_pass_with_commands(
    pool: Arc<Pool>,
    hub: Uuid,
    seams: PolicySeams,
    commands: Option<Arc<dyn RunCommandHost>>,
    audit: AllowAuditSettings,
    stop_confirmation: Option<Arc<StopConfirmationModel>>,
) -> RulePasses {
    let PolicySeams {
        hub_paths,
        proxies,
        observer_host,
        registrations,
        helpers,
        runs,
        pending_tool_contexts,
        activation,
        inline_tools,
        composer,
    } = seams;
    let definitions = crate::hook_definition_reads::hook_definition_reads(Arc::clone(&pool));
    // A step handler's `when` reads sessions and tasks in the step check's own transaction,
    // confined to the verified project (safe_evaluator.py:579, :612).
    let host = hub_paths.as_ref().map(|paths| HookRuleHost {
        machine: hub,
        workspaces: paths.gobby_home.join("agents_workspaces"),
    });
    let (sessions, tasks) = step_helper_reads(host.clone());
    let enforcement = HubToolEnforcement::new(
        Arc::clone(&pool),
        helpers,
        registrations.clone(),
        Arc::clone(&definitions),
        runs,
    )
    .with_helper_reads(sessions, tasks);
    let config = observer_host.config.clone();
    let archive_dir = observer_host.archive_dir.clone();
    let user_home = observer_host.user_home.clone();
    let allow_audit = AllowAudit::configured(audit);
    let observer_reads = ComposedObserverReads::new(Arc::clone(&pool), hub, observer_host);
    let lifecycle = NativeLifecycle::new(
        Arc::new(NativeObservers::new(Arc::new(observer_reads))),
        Arc::new(enforcement),
        proxies,
        Arc::new(EngineProcess),
    )
    .with_active_step_read(Arc::new(HubActiveStepRead::new(Arc::clone(&pool))));
    let driver = NativeRuleDriver::new(
        HubRuleSource::new(Arc::clone(&pool)),
        OwnedHubDriverStore::new(Arc::clone(&pool), hub).with_task_commit_presence(),
        definitions,
        Arc::new(lifecycle),
    )
    .with_node_checkout(|| {
        Box::new(crate::front_door::hook_execution::node_checkout::NodeCheckout::current())
    })
    // Each event reads the epoch published now (core.py:321-330); unpublished, the engine's
    // defaults apply.
    .with_rule_config({
        let config = config.clone();
        move || RuleConfig::from_values(&config.borrow().active_values)
    });
    // One installed-scope evaluator over the driver's own pass, for the gateway and for a
    // rule's inline calls.
    let scope = Arc::new(InstalledScope::new(driver.pass(), Arc::clone(&pool)));
    let driver = driver.with_inline_mcp({
        let pool = Arc::clone(&pool);
        let scope = Arc::clone(&scope);
        let config = config.clone();
        let results = Arc::default();
        move |delivery| {
            Some(Box::new(
                InlineMcpPort::new(
                    Arc::clone(&pool),
                    inline_tools.clone(),
                    Arc::clone(&scope),
                    Arc::clone(&results),
                    &delivery,
                )
                .with_config(&config.borrow().active_values),
            ))
        }
    });
    let driver = match commands {
        Some(commands) => driver.with_run_commands(commands),
        None => driver,
    };
    let pending = Arc::new(IngressPendingContexts::default());
    let driver: Arc<dyn RuleDriver> = Arc::new(AuditedDriver {
        driver: LendingDriver {
            driver,
            pool: Arc::clone(&pool),
            hub,
            paths: hub_paths.map(path_host),
            archive_dir,
            user_home,
            config,
            boot_at: OffsetDateTime::now_utc(),
            pending: Arc::clone(&pending),
            stop_confirmation,
        },
        audit: allow_audit.clone(),
    });
    let admission = Arc::new(SessionAdmission::default());
    let gateway = Arc::new(GatewayPolicy {
        driver: Arc::clone(&driver),
        tools: Arc::clone(&registrations),
        pending: pending_tool_contexts,
        provider_contexts: pending,
        activation: Arc::clone(&activation),
        admission: Arc::clone(&admission),
        scope,
        composer: composer.clone(),
        pool,
        hub,
        host,
    });
    RulePasses {
        allow_audit,
        gateway: gateway.clone(),
        native_after: gateway,
        admission,
        hook: RulePass {
            driver,
            tools: registrations,
            activation,
            composer,
        },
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
