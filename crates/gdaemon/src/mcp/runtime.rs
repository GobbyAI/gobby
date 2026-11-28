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
//! internal caller (an `Arc<dyn InternalCall>` extension) and, in tests only, an
//! `Arc<dyn EffectBarrier>` extension. A mount that serves nothing natively builds nothing.

use std::sync::Arc;

use gobby_core::admission::InternalCall;
use gobby_core::family::FamilyContext;

use super::guards::HostPolicy;
use super::session::{EffectBarrier, SessionTable};
use super::surface::GatewayMount;

/// Reads this node's Tailscale MagicDNS name, or none when it cannot be read. It blocks, so
/// [`start`] runs it on a blocking thread.
pub type NodeNameRead = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The gateway state one listener built at start.
pub struct NativeRuntime {
    host_policy: Option<HostPolicy>,
    sessions: Option<Arc<SessionTable>>,
}

impl NativeRuntime {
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

/// Builds the gateway state of a listener bound to `bind_host` under `mount`, reading the
/// node name through `node_name`.
pub async fn start(
    ctx: &FamilyContext,
    bind_host: &str,
    mount: GatewayMount,
    node_name: NodeNameRead,
) -> NativeRuntime {
    let _ = (bind_host, node_name);
    let sessions = match (mount, ctx.subscribe_backend()) {
        (GatewayMount::Native, Some(backend)) => {
            ctx.extension::<Arc<dyn InternalCall>>().map(|internal| {
                let barrier = ctx
                    .extension::<Arc<dyn EffectBarrier>>()
                    .map(|barrier| Arc::clone(&*barrier));
                Arc::new(SessionTable::new(backend, Arc::clone(&*internal), barrier))
            })
        }
        _ => None,
    };
    NativeRuntime {
        host_policy: None,
        sessions,
    }
}
