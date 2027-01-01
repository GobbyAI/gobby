//! The hook door's one composition. Serve and the door tests both call `hook_extensions`, so
//! the tests exercise the same bindings production inserts. Dormant: the hooks family still
//! resolves Proxy, so nothing routes a delivery to these extensions until activation.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::config::hook_inbox::{AUDIT_MARGIN_KEY, BarrierTiming, audit_drain_bound};
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::Door;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterExecutionPort, AdapterOutcome,
    AdmittedDelivery, LifecycleIdentity, LifecycleRun,
};
use gobby_ingress::node_hooks::{ArchiveCall, ArchiveCallPort};
use gobby_ingress::replay_decision::ArchiveTarget;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_workflows::engine::native_driver::RuleHelpers;
use serde_json::Value;
use uuid::Uuid;

use super::super::hook_execution::replay::{ExecutionSlot, InboxReplay, close_archived};
use super::super::hook_execution::{
    HookExecution, RulePass, claude_projects_root, grok_sessions_root, receipt_store,
    session_codex_observations,
};
use super::allow_audit::{AllowAuditCounts, AllowAuditSettings};
use super::command_effects::command_host;
use super::gateway_slot::GatewaySlot;
use super::observer_host::ObserverHost;
use super::path_host::HubPathFacts;
use super::policy::{
    PolicySeams, RunTerminationSlot, UnboundPendingContexts, rule_pass_with_commands,
};
use super::proxy_hooks::native_proxy_hooks;
use crate::codex_thread_credential::ThreadCredentialDoor;
use crate::hook_activation_reconcile::hub::{HubActivationInputs, hub_session_activation};
use crate::hook_fact_reads::StopConfirmationModel;
use crate::hook_flip_lifecycle::{AdmittedDispatch, HookFlipLifecycle};
use crate::hook_inbox_drain::{CheckedSession, HubInboxDrain, ReplayBinding};
use crate::hook_receipt_ack::HubReceiptAck;
use crate::mcp::registry_hook::NativeToolsSlot;

/// Everything the composition reads, supplied by the caller. No field has a default.
pub struct HookExtensionInputs {
    /// The serve pool every hook owner queries through.
    pub pool: Arc<Pool>,
    /// This hub's machine id.
    pub hub: Uuid,
    /// The Gobby home.
    pub home: PathBuf,
    /// The user's home, where provider CLIs keep their session files.
    pub user_home: Option<PathBuf>,
    /// The daemon's own environment, captured once by the caller. It is never logged.
    pub environment: Vec<(OsString, OsString)>,
    /// The observer host's transcript and configuration inputs.
    pub observer: ObserverHost,
    /// The serve-filled native tools, passed through as the pass's tool registrations.
    pub tools: NativeToolsSlot,
    /// The daemon's one session coordinator, which the lanes share.
    pub coordinator: Arc<SessionCoordinator>,
}

/// What the composition keeps after inserting the door's extensions: the adapter port's slot
/// and the rule passes' shutdown owner.
pub struct HookDoor {
    /// The slot the inserted port reads. It holds only a weak handle, so the context that
    /// carries the port never keeps its own execution alive.
    slot: ExecutionSlot,
    /// The bound execution. Dropping the `HookDoor` drops it, and the port answers 503 again.
    bound: OnceLock<Arc<HookExecution>>,
    lifecycle: HookFlipLifecycle,
    native_refused: bool,
    pub(crate) audit_bound: Option<Duration>,
    failure_writer: Option<Arc<super::pre_dispatch_failure::FailureWriter>>,
}

impl HookDoor {
    /// The door's execution as the web-chat lifecycle port reads it: lazily, through the adapter
    /// port's own slot, so it answers unbound until [`Self::bind`] and again once this door drops.
    pub fn lifecycle_execution(&self) -> Arc<dyn AdapterExecution> {
        Arc::new(AdapterExecutionSlot(Arc::clone(&self.slot)))
    }

    #[cfg(test)]
    pub(crate) fn inbox_drain(&self) -> Option<&crate::hook_inbox_drain::HubInboxDrain> {
        self.lifecycle.drain()
    }

    pub(crate) fn shared_drain(&self) -> Option<Arc<HubInboxDrain>> {
        self.lifecycle.shared_drain()
    }

    /// Fills the adapter execution port from the final family context. The first fill stays.
    pub fn bind(&self, context: &FamilyContext) {
        if self.native_refused {
            return;
        }
        let bound = self
            .bound
            .get_or_init(|| Arc::new(HookExecution::new(context.clone())));
        // A second bind finds the slot filled and changes nothing.
        let _ = self.slot.set(Arc::downgrade(bound));
    }

    /// Drains the rule passes' allow audit within `bound`, or sooner at the audit's own
    /// configured deadline (`logging.allow_audit_shutdown_timeout_seconds`, allow_audit.rs:24).
    /// At `bound` the drain is abandoned and the counts so far are returned.
    pub async fn shutdown(&self, bound: Duration) -> AllowAuditCounts {
        let counts = self.shutdown_audit(bound).await;
        if let Some(drain) = self.lifecycle.drain()
            && let Err(error) = drain.stop_for_shutdown().await
        {
            tracing::error!(target: "gobby.hooks", ?error, "hook inbox drain did not stop");
        }
        counts
    }

    /// The allow audit's configured drain limit.
    pub(crate) fn audit_timeout(&self) -> Duration {
        self.lifecycle.passes().allow_audit.shutdown_timeout()
    }

    pub(crate) async fn shutdown_audit(&self, bound: Duration) -> AllowAuditCounts {
        let audit = &self.lifecycle.passes().allow_audit;
        let (counts, ()) = tokio::join!(tokio::time::timeout(bound, audit.shutdown()), async {
            if let Some(writer) = &self.failure_writer {
                writer.shutdown(tokio::time::Instant::now() + bound).await;
            }
        },);
        counts.unwrap_or_else(|_| audit.counts())
    }
}

/// The adapter port's slot: unavailable until `HookDoor::bind` fills it, and again once its
/// `HookDoor` is dropped.
struct AdapterExecutionSlot(ExecutionSlot);

struct NodeArchiveCall {
    slot: ExecutionSlot,
    hub: Uuid,
    budget: Duration,
}

impl ArchiveCall for NodeArchiveCall {
    fn close<'a>(
        &'a self,
        envelope: &'a Value,
        target: ArchiveTarget,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        let binding = ReplayBinding {
            hub_machine: self.hub,
            session: Some(CheckedSession {
                id: target.session_id,
                project_id: target.project_id,
            }),
        };
        Box::pin(close_archived(
            &self.slot,
            envelope,
            binding,
            EpochScope::Remote(target.machine_id),
            self.budget,
        ))
    }
}

impl AdapterExecution for AdapterExecutionSlot {
    fn execute(
        &self,
        delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        let bound = self.0.get().and_then(Weak::upgrade);
        Box::pin(async move {
            match bound {
                Some(execution) => execution.execute(delivery).await,
                None => Err(AdapterExecutionError::Unavailable {
                    message: "adapter execution is not bound".to_owned(),
                }),
            }
        })
    }

    fn execute_lifecycle(
        &self,
        delivery: AdmittedDelivery,
        trusted: LifecycleIdentity,
    ) -> BoxFut<'_, Result<LifecycleRun, AdapterExecutionError>> {
        let bound = self.0.get().and_then(Weak::upgrade);
        Box::pin(async move {
            match bound {
                Some(execution) => execution.execute_lifecycle(delivery, trusted).await,
                None => Err(AdapterExecutionError::Unavailable {
                    message: "adapter execution is not bound".to_owned(),
                }),
            }
        })
    }
}

/// Inserts the hook door's extensions into `extensions` and returns their owner.
pub async fn hook_extensions(inputs: HookExtensionInputs, extensions: &mut Extensions) -> HookDoor {
    hook_extensions_with_backend(inputs, extensions, RouteBackend::Proxy).await
}

pub(crate) async fn hook_extensions_with_backend(
    inputs: HookExtensionInputs,
    extensions: &mut Extensions,
    backend: RouteBackend,
) -> HookDoor {
    let watchdog = std::env::current_exe().ok();
    if watchdog.is_none() {
        tracing::warn!(target: "gobby.hooks", "could not locate the hook command watchdog executable");
    }
    hook_extensions_for_backend(inputs, extensions, watchdog, backend).await
}

/// Compose the hook door with an explicit executable for child watchdog dispatch.
pub async fn hook_extensions_with_watchdog(
    inputs: HookExtensionInputs,
    extensions: &mut Extensions,
    watchdog: Option<PathBuf>,
) -> HookDoor {
    hook_extensions_for_backend(inputs, extensions, watchdog, RouteBackend::Proxy).await
}

pub(crate) async fn hook_extensions_for_backend(
    inputs: HookExtensionInputs,
    extensions: &mut Extensions,
    watchdog: Option<PathBuf>,
    backend: RouteBackend,
) -> HookDoor {
    let HookExtensionInputs {
        pool,
        hub,
        home,
        user_home,
        environment,
        observer,
        tools,
        coordinator,
    } = inputs;
    let (audit, audit_bound, timing) = {
        let epoch = observer.config.borrow();
        let values = &epoch.active_values;
        let audit = AllowAuditSettings::from_values(values);
        let audit_bound = audit_drain_bound(audit.shutdown_timeout, values.get(AUDIT_MARGIN_KEY))
            .inspect_err(|error| tracing::error!(target: "gobby.hooks", %error, "hook audit drain timing is invalid"))
            .ok();
        let timing = BarrierTiming::resolve(|key| values.get(key).cloned())
            .inspect_err(|error| tracing::error!(target: "gobby.hooks", %error, "hook inbox timing is invalid"))
            .ok();
        (audit, audit_bound, timing)
    };
    let native_refused =
        backend == RouteBackend::Native && (timing.is_none() || audit_bound.is_none());
    let user_home = user_home.as_deref();
    extensions.insert(receipt_store(Arc::clone(&pool)));
    extensions.insert(grok_sessions_root(user_home));
    extensions.insert(session_codex_observations(user_home));
    let claude_config_dir = environment
        .iter()
        .find(|(name, _)| name == "CLAUDE_CONFIG_DIR")
        .map(|(_, value)| value.as_os_str());
    extensions.insert(claude_projects_root(user_home, claude_config_dir));
    extensions.insert(crate::cwd_marker_checkouts::extension(Arc::clone(&pool), &home).await);
    extensions
        .insert(ThreadCredentialDoor::new(Arc::clone(&pool), hub.to_string(), home.clone()).port());
    // The hook door and the gateway share one activation (result_handling.py:139-149).
    let activation = hub_session_activation(HubActivationInputs {
        pool: Arc::clone(&pool),
        hub,
        coordinator,
        user_home: observer.user_home.clone(),
        config: observer.config.clone(),
        home: home.clone(),
    });
    let commands = watchdog.map(|watchdog| {
        command_host(
            Arc::clone(&pool),
            home.clone(),
            environment.iter().cloned().collect(),
            watchdog,
        )
    });
    // Without the hub's path facts no path host is lent, and path helpers fail closed.
    let hub_paths = HubPathFacts::from_process();
    if hub_paths.is_none() {
        tracing::error!("Hook door could not read the hub path facts; path helpers fail closed");
    }
    // Empty until TERM-HOST binds the run ender (#26036).
    let runs = RunTerminationSlot::default();
    extensions.insert(runs.clone());
    let passes = rule_pass_with_commands(
        Arc::clone(&pool),
        hub,
        PolicySeams {
            hub_paths,
            // RTK resolves from the daemon's environment and the managed install under the
            // user's home.
            proxies: native_proxy_hooks(
                observer.user_home.clone(),
                environment.into_iter().collect(),
            ),
            observer_host: observer,
            inline_tools: tools.clone(),
            registrations: Arc::new(tools),
            helpers: Arc::new(RuleHelpers::new()),
            runs: Arc::new(runs),
            pending_tool_contexts: Arc::new(UnboundPendingContexts),
            activation,
            composer: extensions
                .get::<crate::wake_host::NativeComposerLedger>()
                .map(|ledger| Arc::clone(&ledger.0)),
        },
        commands,
        audit,
        extensions.get::<StopConfirmationModel>(),
    );
    // One admission table for the live hooks, the replayed ones and the gateway's rule pass.
    let admission = Arc::clone(&passes.admission);
    let mut failure_writer = None;
    if !native_refused {
        extensions.insert(Door::new(Arc::clone(&admission)));
        // Serve published the slot when hooks resolve Native; the gateway answers through it.
        failure_writer = extensions.get::<GatewaySlot>().and_then(|gateway| {
            passes.bind_gateway(&gateway);
            gateway.failure_writer.get().cloned()
        });
        extensions.insert(RulePass {
            driver: Arc::clone(&passes.hook.driver),
            tools: Arc::clone(&passes.hook.tools),
            activation: Arc::clone(&passes.hook.activation),
            composer: passes.hook.composer.clone(),
        });
    }
    let slot = Arc::new(OnceLock::new());
    let timing = timing.filter(|_| !native_refused);
    if let Some(timing) = timing {
        extensions.insert(ArchiveCallPort(Arc::new(NodeArchiveCall {
            slot: Arc::clone(&slot),
            hub,
            budget: timing.budget,
        })));
    }
    extensions.insert(AdapterExecutionPort(Arc::new(AdapterExecutionSlot(
        Arc::clone(&slot),
    ))));
    let drain = timing
        .filter(|_| backend == RouteBackend::Native && !cfg!(windows))
        .map(|timing| {
            let inbox = home.join("hooks/inbox");
            let replay = Arc::new(InboxReplay::new(
                Arc::clone(&pool),
                admission,
                inbox.clone(),
                Arc::clone(&slot),
                timing.budget,
            ));
            let dispatch = Arc::new(AdmittedDispatch::new(
                Arc::clone(&pool),
                home.clone(),
                replay,
            ));
            let receipts = Arc::new(HubReceiptAck::new(Arc::clone(&pool)));
            HubInboxDrain::with_timing(pool, home, inbox, dispatch, receipts, timing)
        });
    HookDoor {
        slot,
        bound: OnceLock::new(),
        lifecycle: HookFlipLifecycle::with_drain(passes, drain),
        native_refused,
        audit_bound,
        failure_writer,
    }
}
