//! Serve's hook door: composes `hook_extensions` once the configuration watch exists, binds
//! the adapter port from the final context, and drains the allow audit after the doors close.
//! Dormant: the hooks family resolves Proxy until activation.

use std::sync::Mutex;
use std::time::Duration;

use gobby_core::family::{ContextParts, FamilyContext};
use gobby_sessions::transcript_service::TranscriptHost;

use crate::front_door::hook_runtime::hook_extensions::{
    HookDoor, HookExtensionInputs, hook_extensions,
};
use crate::front_door::hook_runtime::observer_host::ObserverHost;
use crate::mcp::registry_hook::NativeToolsSlot;

const TARGET: &str = "gobby.hooks";

/// The most shutdown waits for the allow audit to drain. The audit stops sooner at its own
/// configured deadline (2 s unless set; allow_audit.rs:27).
const AUDIT_DRAIN_BOUND: Duration = Duration::from_secs(5);

/// Carries the composed door from family start to serve, which takes it once. After the take
/// the context holds no path back to the door's execution.
struct HookDoorHandoff(Mutex<Option<HookDoor>>);

/// Composes the hook door into `parts`, read through `ctx`, the context built from them.
/// Without the hub pool, a UUID machine id, the user's home, the transcript host or the native
/// tools slot nothing is inserted, and the door answers unbound.
pub(super) async fn install(ctx: &FamilyContext, parts: &mut ContextParts) {
    let Some(inputs) = inputs(ctx, parts) else {
        return;
    };
    let door = hook_extensions(inputs, &mut parts.extensions).await;
    parts
        .extensions
        .insert(HookDoorHandoff(Mutex::new(Some(door))));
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

/// Takes the composed door out of the final context and binds its adapter port from it. Serve
/// keeps the door for the daemon's lifetime.
pub(super) fn bind(ctx: &FamilyContext) -> Option<HookDoor> {
    let door = ctx.extension::<HookDoorHandoff>()?.0.lock().ok()?.take()?;
    door.bind(ctx);
    Some(door)
}

/// Drains the allow audit once the doors have closed. Logs counts only.
pub(super) async fn shutdown(door: Option<HookDoor>) {
    if let Some(door) = door {
        let counts = door.shutdown(AUDIT_DRAIN_BOUND).await;
        tracing::info!(target: TARGET, ?counts, "hook door allow audit drained");
    }
}
