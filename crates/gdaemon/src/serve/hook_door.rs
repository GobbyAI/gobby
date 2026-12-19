//! Serve's hook door: composes `hook_extensions` once the configuration watch exists, binds
//! the adapter port from the final context, and drains the allow audit after the doors close.
//! Dormant: the hooks family resolves Proxy until activation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ContextParts, Extensions, FamilyContext};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::transcript_service::TranscriptHost;

use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::front_door::hook_runtime::hook_extensions::{
    HookDoor, HookExtensionInputs, hook_extensions,
};
use crate::front_door::hook_runtime::observer_host::ObserverHost;
use crate::hook_handlers::composer::provider_recovery::RecoveryJobs;
use crate::hook_inbox_drain::HubInboxDrain;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::dispatch::PreDispatch;
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::websocket::broker::BroadcastBroker;

const TARGET: &str = "gobby.hooks";

/// The most shutdown waits for the allow audit to drain. The audit stops sooner at its own
/// configured deadline (2 s unless set; allow_audit.rs:27).
const AUDIT_DRAIN_BOUND: Duration = Duration::from_secs(5);

/// The composed door and the hub inbox drain its recovery step bound, kept by serve for the
/// daemon's lifetime.
pub(super) struct ServedDoor {
    door: HookDoor,
    drain: Option<Arc<HubInboxDrain>>,
}

/// Carries the composed door from family start to serve, which takes it once. After the take
/// the context holds no path back to the door's execution.
struct HookDoorHandoff(Mutex<Option<ServedDoor>>);

/// Composes the hook door into `parts`, read through `ctx`, the context built from them.
/// Without the hub pool, a UUID machine id, the user's home, the transcript host or the native
/// tools slot nothing is inserted, and the door answers unbound.
pub(super) async fn install(ctx: &FamilyContext, parts: &mut ContextParts) {
    let Some(inputs) = inputs(ctx, parts) else {
        return;
    };
    let handles = lane_handles(ctx, parts, &inputs);
    let door = hook_extensions(inputs, &mut parts.extensions).await;
    let drain = recovery_steps(ctx, parts);
    if let Some(handles) = handles {
        parts.extensions.insert(LaneHandles {
            drain: drain.clone(),
            ..handles
        });
    }
    lifecycle_feeds(ctx, parts, &door);
    interactions(ctx, parts).await;
    parts
        .extensions
        .insert(HookDoorHandoff(Mutex::new(Some(ServedDoor {
            door,
            drain,
        }))));
}

/// The composition's inputs from serve's handles, or None when one is missing.
fn inputs(ctx: &FamilyContext, parts: &ContextParts) -> Option<HookExtensionInputs> {
    let pool = ctx.serve_pool()?;
    let transcripts = ctx.extension::<TranscriptHost>()?;
    let tools = ctx.extension::<NativeToolsSlot>()?;
    let hub = gobby_core::machine::read_machine_id_from_home(&parts.home)
        .ok()
        .and_then(|id| id.parse().ok());
    let (Some(hub), Some(user_home)) = (hub, std::env::home_dir()) else {
        tracing::warn!(target: TARGET, "the hook door needs a UUID machine id and a user home; it stays unbound");
        return None;
    };
    // The unconfigured default; each pass reads a configured archive from the epoch.
    let archive_dir = transcripts.archive_root(None);
    Some(HookExtensionInputs {
        pool,
        hub,
        home: parts.home.clone(),
        user_home: Some(user_home.clone()),
        environment: std::env::vars_os().collect(),
        observer: ObserverHost {
            user_home,
            archive_dir,
            transcript_permits: std::sync::Arc::clone(transcripts.permits()),
            config: parts.config.clone(),
            // One cache for the daemon: serve composes the door once.
            native_failures: Default::default(),
        },
        tools: NativeToolsSlot::clone(&tools),
    })
}

/// The lanes' shared handles from values already in hand: no I/O and no await. The daemon's
/// one wake dispatcher, recovery owner and session coordinator are built here. None when serve
/// published no worker operations, activity pulse, transcript host or status worker.
fn lane_handles(
    ctx: &FamilyContext,
    parts: &ContextParts,
    inputs: &HookExtensionInputs,
) -> Option<LaneHandles> {
    Some(LaneHandles {
        pool: Arc::clone(&inputs.pool),
        home: inputs.home.clone(),
        user_home: inputs.observer.user_home.clone(),
        hub: inputs.hub,
        config: parts.config.clone(),
        publisher: Arc::clone(&parts.publisher),
        worker_ops: ctx.extension::<WorkerOps>()?,
        activity: ctx.extension::<ActivityPulse>()?,
        transcripts: ctx.extension::<TranscriptHost>()?,
        tools: ctx.extension::<NativeToolsSlot>()?,
        status: ctx.extension::<StatusWorker>()?,
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker: BroadcastBroker::clone(&*ctx.extension::<BroadcastBroker>()?),
    })
}

/// The hub's recovery steps on the bound path. Unbound: no inbox drain.
fn recovery_steps(_ctx: &FamilyContext, _parts: &mut ContextParts) -> Option<Arc<HubInboxDrain>> {
    None
}

/// The lifecycle feeds the bound door serves. Unbound: none.
fn lifecycle_feeds(_ctx: &FamilyContext, _parts: &mut ContextParts, _door: &HookDoor) {}

/// The pending interactions the bound door holds open. Unbound: none.
async fn interactions(_ctx: &FamilyContext, _parts: &mut ContextParts) {}

/// The gateway's pre-dispatch policy for the front door's routes. Unbound: the preflight as
/// given.
pub fn gateway(
    _routes: &BTreeMap<String, RouteBackend>,
    preflight: Option<Arc<dyn PreDispatch>>,
    _extensions: &mut Extensions,
) -> Option<Arc<dyn PreDispatch>> {
    preflight
}

/// Takes the composed door out of the final context and binds its adapter port from it. Serve
/// keeps the door for the daemon's lifetime.
pub(super) fn bind(ctx: &FamilyContext) -> Option<ServedDoor> {
    let served = ctx.extension::<HookDoorHandoff>()?.0.lock().ok()?.take()?;
    served.door.bind(ctx);
    Some(served)
}

/// Drains the allow audit once the doors have closed, then stops the hub's recovery. Logs
/// counts only.
pub(super) async fn shutdown(served: Option<ServedDoor>) {
    if let Some(ServedDoor { door, drain }) = served {
        let counts = door.shutdown(AUDIT_DRAIN_BOUND).await;
        tracing::info!(target: TARGET, ?counts, "hook door allow audit drained");
        stop_recovery(drain).await;
    }
}

/// Stops the hub inbox drain after the allow audit. Unbound: nothing to stop.
async fn stop_recovery(_drain: Option<Arc<HubInboxDrain>>) {}
