//! The native gateway's runtime: what a listener builds once, when it starts, for the
//! gateway surface to serve from.
//!
//! [`start`] is the one way the gateway's listener state is built. For a native mount it
//! reads the configuration epoch once, reads this node's Tailscale name once (on a blocking
//! thread, and only while `/mcp` is exposed), and builds the [`HostPolicy`] for the bind
//! host from what it read. It also builds the [`SessionTable`] over the context's backend
//! status watch and internal caller, with its cleanup task. The listener installs the
//! returned [`NativeRuntime`] as a family context extension, where the gateway surface
//! finds it. A configuration change after start does not move the running policy, and the
//! cleanup task stops when the runtime is dropped.
//!
//! The context supplies the seams the runtime is built over: the backend status watch, the
//! internal caller (an `Arc<dyn InternalCall>` extension), the native tools the gateway
//! dispatches to (a [`NativeTools`] extension) and, in tests only, an
//! `Arc<dyn EffectBarrier>` extension. A mount that serves nothing natively builds nothing.

use std::path::Path;
use std::sync::Arc;

use gobby_core::admission::InternalCall;
use gobby_core::family::FamilyContext;
use gobby_core::tailscale;
use serde_json::{Map, Value};
use tokio::task::JoinHandle;

use super::cancel::Registry;
use super::guards::{Exposure, ExposureMode, HostPolicy, listener_hosts};
use super::intercept::NativeTools;
use super::session::{EffectBarrier, SessionTable};
use super::surface::GatewayMount;

/// Reads this node's Tailscale MagicDNS name, or none when it cannot be read. It blocks, so
/// [`start`] runs it on a blocking thread.
pub type NodeNameRead = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The production node-name read: `tailscale status --json`, found on `PATH` as Python's
/// `shutil.which("tailscale")` finds it, under the five-second deadline.
pub fn tailscale_node_name() -> NodeNameRead {
    Arc::new(|| tailscale::node_name(Path::new("tailscale"), tailscale::READ_TIMEOUT))
}

/// The gateway state one listener built at start.
pub struct NativeRuntime {
    host_policy: Option<HostPolicy>,
    sessions: Option<Arc<SessionTable>>,
    tools: Option<Arc<NativeTools>>,
    pub(super) metrics_pool: Option<Arc<gobby_core::postgres_pool::Pool>>,
    cancel: Option<Arc<Registry>>,
    cleanup: Option<JoinHandle<()>>,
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
    /// Stops the session table's cleanup task, so no task outlives the runtime.
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup.abort();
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
            host_policy: None,
            sessions: None,
            tools: None,
            metrics_pool: None,
            cancel: None,
            cleanup: None,
        };
    }
    let epoch = read_epoch();
    let name = read_node_name(&epoch.active_values, node_name).await;
    let host_policy = listener_hosts(mount, &epoch.active_values, &mut || name.clone())
        .and_then(|admitted| HostPolicy::for_bind(bind_host, &admitted));
    let sessions = ctx.subscribe_backend().and_then(|backend| {
        ctx.extension::<Arc<dyn InternalCall>>().map(|internal| {
            let barrier = ctx
                .extension::<Arc<dyn EffectBarrier>>()
                .map(|barrier| Arc::clone(&*barrier));
            Arc::new(SessionTable::new(backend, Arc::clone(&*internal), barrier))
        })
    });
    let cleanup = sessions
        .as_ref()
        .map(|table| tokio::spawn(Arc::clone(table).cleanup()));
    NativeRuntime {
        host_policy,
        sessions,
        tools: ctx.extension::<NativeTools>(),
        metrics_pool: ctx.serve_pool(),
        cancel: Some(Arc::new(Registry::new())),
        cleanup,
    }
}

/// Reads the node name once on a blocking thread while `values` expose `/mcp`, and never
/// otherwise. A read that cannot finish admits no name, as a failed read does.
async fn read_node_name(values: &Map<String, Value>, node_name: NodeNameRead) -> Option<String> {
    if Exposure::from_values(values).mode == ExposureMode::Off {
        return None;
    }
    match tokio::task::spawn_blocking(move || node_name()).await {
        Ok(name) => name,
        Err(error) => {
            tracing::warn!(
                "/mcp exposure host not admitted; Tailscale node name read failed: {error}"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
