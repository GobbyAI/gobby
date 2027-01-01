//! The native gateway's runtime: what a listener builds once, when it starts, for the
//! gateway surface to serve from.
//!
//! [`start`] is the one way the gateway's listener state is built. For a native mount it
//! reads the configuration epoch once, reads this node's Tailscale name once (on a blocking
//! thread, and only while `/mcp` is exposed), and builds the [`HostPolicy`] for the bind
//! host from what it read. It also builds the [`SessionTable`] over the context's backend
//! status watch and internal caller, with its cleanup task, and the cancel registry with
//! its sweep. The listener installs the returned [`NativeRuntime`] as a family context
//! extension, where the gateway surface finds it. A configuration change after start does
//! not move the running policy, and the cleanup task and the sweep stop when the runtime is
//! dropped.
//!
//! The context supplies the seams the runtime is built over: the backend status watch, the
//! internal caller (an `Arc<dyn InternalCall>` extension), the native tools the gateway
//! dispatches to (a [`NativeTools`] extension) and, in tests only, an
//! `Arc<dyn EffectBarrier>` extension. A mount that serves nothing natively builds nothing.

use std::path::Path;
use std::sync::Arc;

use gobby_core::admission::InternalCall;
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::append_unlocked_tool;
use gobby_core::tailscale;
use serde_json::{Map, Value};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::startup::diagnostics::StartupDiagnostics;

use super::cancel::Registry;
use super::external::ExternalBackend;
use super::guards::{Exposure, ExposureMode, HostPolicy, listener_hosts};
use super::intercept::NativeTools;
use super::leases::{LeaseError, LeaseStore, Leases};
use super::session::{EffectBarrier, SessionTable};
use super::surface::{GatewayMount, McpTransport};

/// Dispatch and registry operations share the explicitly supplied backend. The default
/// composer leaves this extension absent until external native routing is enabled.
pub(crate) fn attach_external(tools: NativeTools, extensions: &mut Extensions) -> NativeTools {
    match extensions.get::<ExternalBackend>() {
        Some(backend) => {
            use gobby_obs::status::{ExternalMcpStatus, InternalMcpStatus};

            let registry = tools.registry();
            let native: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
                registry
                    .servers()
                    .map(|(name, _)| {
                        (
                            name.to_owned(),
                            registry
                                .tools(name)
                                .map(|tool| tool.name().to_owned())
                                .collect(),
                        )
                    })
                    .collect();
            let status: Arc<dyn ExternalMcpStatus> = backend.clone();
            extensions.insert(status);
            let owner = backend.clone();
            extensions.insert(InternalMcpStatus(Box::new(move || {
                let mut tools = native.clone();
                if let Some(worker) = owner.worker_inventory() {
                    for (server, entries) in worker.iter() {
                        tools
                            .entry(server.clone())
                            .or_default()
                            .extend(entries.keys().cloned());
                    }
                }
                tools
                    .into_iter()
                    .map(|(name, entries)| (name, entries.len() as i64))
                    .collect()
            })));
            tools.with_external(backend)
        }
        None => tools,
    }
}

pub(crate) fn external_owner(ctx: &FamilyContext) -> bool {
    ctx.extension::<ExternalBackend>().is_some()
}

/// Reads this node's Tailscale MagicDNS name, or none when it cannot be read. It blocks, so
/// [`start`] runs it on a blocking thread.
pub type NodeNameRead = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The production node-name read: `tailscale status --json`, found on `PATH` as Python's
/// `shutil.which("tailscale")` finds it, under the five-second deadline.
pub fn tailscale_node_name() -> NodeNameRead {
    Arc::new(|| tailscale::node_name(Path::new("tailscale"), tailscale::READ_TIMEOUT))
}

/// The listener uses the process's serve pool for lease writes.
pub(crate) fn shared_hub_leases(pool: Arc<Pool>) -> Arc<Leases> {
    Arc::new(Leases::new(Arc::new(SharedHubLeases(pool))))
}

struct SharedHubLeases(Arc<Pool>);

impl LeaseStore for SharedHubLeases {
    fn append<'a>(
        &'a self,
        session_id: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            let session = Uuid::parse_str(session_id).map_err(|_| LeaseError::NotASession)?;
            append_unlocked_tool(&self.0, session, entry)
                .await
                .map_err(LeaseError::Write)
        })
    }

    fn observe_server<'a>(
        &'a self,
        session_id: &'a str,
        server: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            let session = Uuid::parse_str(session_id).map_err(|_| LeaseError::NotASession)?;
            super::listed_servers::append(&self.0, session, server)
                .await
                .map_err(LeaseError::Write)
        })
    }
}

/// The gateway state one listener built at start.
pub struct NativeRuntime {
    pub(super) status: Option<super::status::Status>,
    host_policy: Option<HostPolicy>,
    sessions: Option<Arc<SessionTable>>,
    tools: Option<Arc<NativeTools>>,
    pub(super) metrics_pool: Option<Arc<gobby_core::postgres_pool::Pool>>,
    cancel: Option<Arc<Registry>>,
    cleanup: Option<JoinHandle<()>>,
    sweeper: Option<JoinHandle<()>>,
}

impl NativeRuntime {
    /// The cancel registry every call this listener serves is admitted in, or none when
    /// the mount serves nothing natively.
    pub fn cancel(&self) -> Option<&Arc<Registry>> {
        self.cancel.as_ref()
    }

    /// The native tools the gateway dispatches to, or none when the mount serves nothing
    /// natively; with none, every request is relayed.
    pub fn tools(&self) -> Option<&Arc<NativeTools>> {
        self.tools.as_ref()
    }

    /// Drain the explicitly composed external backend before the owner drops its runtime.
    pub(crate) async fn shutdown_external(&self) {
        if let Some(sessions) = &self.sessions {
            sessions.stop_native();
        }
        if let Some(external) = self.tools().and_then(|tools| tools.external()) {
            external.shutdown().await;
        }
    }

    /// The Host and Origin allowance read at start, or none when the mount serves nothing
    /// natively or the bind is not loopback.
    pub fn host_policy(&self) -> Option<&HostPolicy> {
        self.host_policy.as_ref()
    }

    /// The session table, or none when the mount serves nothing natively or the context
    /// has no backend status watch or internal caller.
    pub fn sessions(&self) -> Option<&Arc<SessionTable>> {
        self.sessions.as_ref()
    }
}

impl Drop for NativeRuntime {
    /// Stops the session table's cleanup task and the cancel registry's sweep, so no task
    /// outlives the runtime.
    fn drop(&mut self) {
        if let Some(sessions) = &self.sessions {
            sessions.stop_native();
        }
        for task in [self.cleanup.take(), self.sweeper.take()]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
    }
}

/// Builds the gateway state of a listener bound to `bind_host` under `mount`, reading the
/// node name through `node_name`. It runs inside a Tokio runtime, where the cleanup task
/// is spawned.
pub async fn start(
    ctx: &FamilyContext,
    bind_host: &str,
    mount: GatewayMount,
    node_name: NodeNameRead,
) -> NativeRuntime {
    start_with_epoch(ctx, bind_host, mount, node_name, || ctx.config_epoch()).await
}

async fn start_with_epoch(
    ctx: &FamilyContext,
    bind_host: &str,
    mount: GatewayMount,
    node_name: NodeNameRead,
    read_epoch: impl FnOnce() -> gobby_core::family::ConfigEpoch,
) -> NativeRuntime {
    if mount == GatewayMount::Proxy {
        return NativeRuntime {
            status: None,
            host_policy: None,
            sessions: None,
            tools: None,
            metrics_pool: None,
            cancel: None,
            cleanup: None,
            sweeper: None,
        };
    }
    let epoch = read_epoch();
    let diagnostics = ctx.extension::<StartupDiagnostics>();
    let name = read_node_name(&epoch.active_values, node_name, diagnostics.as_deref()).await;
    let host_policy = listener_hosts(mount, &epoch.active_values, &mut || name.clone())
        .and_then(|admitted| HostPolicy::for_bind(bind_host, &admitted));
    let barrier = ctx
        .extension::<Arc<dyn EffectBarrier>>()
        .map(|barrier| Arc::clone(&*barrier));
    let sessions = ctx.subscribe_backend().and_then(|backend| {
        ctx.extension::<Arc<dyn InternalCall>>().map(|internal| {
            Arc::new(SessionTable::new(
                backend,
                Arc::clone(&*internal),
                barrier.clone(),
            ))
        })
    });
    let sessions = sessions.or_else(|| {
        (ctx.extension::<McpTransport>().as_deref() == Some(&McpTransport::Native))
            .then(|| Arc::new(SessionTable::native_only(barrier)))
    });
    let cleanup = sessions
        .as_ref()
        .map(|table| tokio::spawn(Arc::clone(table).cleanup()));
    let cancel = Arc::new(Registry::new());
    let sweeper = tokio::spawn(Arc::clone(&cancel).sweeper());
    NativeRuntime {
        status: ctx
            .extension::<super::status::StatusPorts>()
            .zip(ctx.extension::<gobby_obs::MetricsStarted>())
            .map(|(ports, started)| super::status::Status {
                ports: *ports,
                started: started.0,
            }),
        host_policy,
        sessions,
        tools: ctx.extension::<NativeTools>(),
        metrics_pool: ctx.serve_pool(),
        cancel: Some(cancel),
        cleanup,
        sweeper: Some(sweeper),
    }
}

/// Reads the node name once on a blocking thread while `values` expose `/mcp`, and never
/// otherwise. A read that cannot finish admits no name, as a failed read does.
async fn read_node_name(
    values: &Map<String, Value>,
    node_name: NodeNameRead,
    diagnostics: Option<&StartupDiagnostics>,
) -> Option<String> {
    if Exposure::from_values(values).mode == ExposureMode::Off {
        return None;
    }
    match tokio::task::spawn_blocking(move || node_name()).await {
        Ok(name) => {
            if name.is_none()
                && let Some(diagnostics) = diagnostics
            {
                diagnostics.tailscale_node_name_unavailable();
            }
            name
        }
        Err(_) => {
            tracing::warn!("/mcp exposure host not admitted; Tailscale node name read failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::cancel::{RETENTION, SWEEP_EVERY, Scope};

    #[tokio::test]
    async fn native_listener_start_reads_the_config_epoch_once() {
        let ctx = FamilyContext::unconfigured();
        let mut reads = 0;
        let _runtime = start_with_epoch(
            &ctx,
            "127.0.0.1",
            GatewayMount::Native,
            Arc::new(|| None),
            || {
                reads += 1;
                ctx.config_epoch()
            },
        )
        .await;

        assert_eq!(reads, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn native_listener_start_sweeps_the_cancel_registry() {
        let ctx = FamilyContext::unconfigured();
        let runtime = start(&ctx, "127.0.0.1", GatewayMount::Native, Arc::new(|| None)).await;
        let registry = runtime.cancel().cloned();
        let held = registry.as_ref().map(|registry| {
            registry.cancel(&Scope::new("session-a"), "call-1");
            registry.buckets()
        });
        tokio::time::advance(RETENTION + SWEEP_EVERY).await;
        // Lets the sweep run the ticks that came due.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let reaped = registry.as_ref().map(|registry| registry.buckets());
        assert_eq!((held, reaped), (Some(1), Some(0)));
    }
}
