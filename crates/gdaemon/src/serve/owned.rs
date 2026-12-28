//! The runtime owner and the public doors as one unit: they start together, and the end of
//! either ends both.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::FutureExt as _;
use gobby_core::bootstrap::{HubDatabaseBootstrap, RouteBackend};
use gobby_terminals::family::RouteLatch;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_rustls::rustls::ServerConfig;

use super::{ListenerShared, PublicListener, serve_with_runtime};
use crate::completion_delivery::DeliveryStop;
use crate::family_start::ProcessFamilies;
use crate::front_door::auth::AuthState;
use crate::lifecycle::backend::BackendSupervisor;
use crate::lifecycle::stop::budget::by_end;
use crate::state::RuntimeState;

/// Covers both five-second stdio stop phases with room for scheduling and reaping.
const EXTERNAL_MCP_DRAIN: Duration = Duration::from_secs(12);

/// What the runtime owner task runs.
pub(super) struct Owner {
    pub(super) state: Arc<RuntimeState>,
    pub(super) supervisor: BackendSupervisor,
    pub(super) bootstrap: HubDatabaseBootstrap,
    pub(super) terminals: RouteLatch,
    pub(super) home: PathBuf,
    /// The admitted start's families, or the refusal already published on the supervisor.
    pub(super) started: std::result::Result<ProcessFamilies, String>,
    /// The completion deliverer for a Rust-runner worker, stopped once the owner ends.
    pub(super) delivery: Option<DeliveryStop>,
}

/// What the public listeners serve.
pub(super) struct Doors<'a> {
    pub(super) listeners: Vec<PublicListener>,
    pub(super) routes: &'a BTreeMap<String, RouteBackend>,
    pub(super) tls: Option<Arc<ServerConfig>>,
    pub(super) auth: Arc<AuthState>,
    /// Everything but the runtime and the family context, which the owner supplies.
    pub(super) shared: ListenerShared,
}

/// Runs the runtime owner and the doors until `signal` or the owner's own end, then ends both.
/// `tasks` are aborted in order once the doors stop. True when `signal` arrived, during the
/// teardown included.
pub(super) async fn serve_owned(
    owner: Owner,
    doors: Doors<'_>,
    tasks: Vec<JoinHandle<()>>,
    signal: impl Future<Output = ()>,
) -> Result<bool> {
    let Owner {
        state,
        supervisor,
        bootstrap,
        terminals,
        home,
        started,
        delivery,
    } = owner;
    let stop_control = supervisor.stop_control();
    let (stop, shutdown) = watch::channel(false);
    let runtime = Some(Arc::clone(&state));
    let native_ws = doors.shared.native_ws.clone();
    let owned_ws = native_ws.clone();
    let native_routes = doors.shared.native.clone();
    let (context, mut lifecycle) = match started {
        Ok(families) => (
            Some(Arc::new(families.ctx.clone())),
            tokio::spawn(async move {
                state
                    .run(
                        supervisor,
                        shutdown,
                        bootstrap,
                        terminals,
                        home,
                        (families, native_routes),
                        owned_ws,
                    )
                    .await
            }),
        ),
        Err(_) => (
            None,
            tokio::spawn(RuntimeState::hold_refused(supervisor, shutdown)),
        ),
    };
    let mcp = context
        .as_ref()
        .and_then(|context| context.extension::<crate::mcp::runtime::NativeRuntime>());
    let mut owner_result = None;
    let mut signalled = false;
    let mut signal = pin!(signal);
    let result = serve_with_runtime(
        doors.listeners,
        doors.routes,
        doors.tls,
        doors.auth,
        ListenerShared {
            runtime,
            context,
            ..doors.shared
        },
        async {
            tokio::select! {
                () = &mut signal => { signalled = true; },
                finished = &mut lifecycle => { owner_result = Some(finished); },
            }
        },
    )
    .await;
    // Sockets stay open until the owner has deactivated the families.
    if let Some(native_ws) = &native_ws {
        native_ws.begin_shutdown();
    }
    for task in &tasks {
        task.abort();
    }
    stop.send_replace(true);
    if let Some(mcp) = mcp {
        let cap = Instant::now() + EXTERNAL_MCP_DRAIN;
        let deadline = stop_control.socket_cut().map_or(cap, |cut| cut.min(cap));
        if by_end(Some(deadline), mcp.shutdown_external())
            .await
            .is_none()
        {
            tracing::warn!(target: "gobby.mcp", "external MCP shutdown exceeded its teardown allocation");
        }
    }
    let finished = match owner_result {
        Some(finished) => finished,
        None => lifecycle.await,
    };
    if let Some(delivery) = delivery {
        delivery.stop().await;
    }
    // An owner that held no services, failed or ran out of time leaves the sockets to this call,
    // under the owner's own cut. Past it, its one poll retires what is left and waits on no
    // hook or drain; the runtime's end takes what still runs.
    if let Some(native_ws) = &native_ws
        && by_end(stop_control.socket_cut(), native_ws.shutdown())
            .await
            .is_none()
    {
        tracing::warn!(
            target: "gobby.daemon",
            "the WebSocket shutdown exceeded its teardown allocation"
        );
    }
    finished.context("runtime owner task failed")??;
    // A signal during the teardown counts too.
    signalled = signalled || signal.now_or_never().is_some();
    result.map(|()| signalled)
}
