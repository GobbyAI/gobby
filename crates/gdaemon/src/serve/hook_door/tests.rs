use std::path::Path;

use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use uuid::Uuid;

use super::*;
use crate::front_door::hook_runtime::hook_extensions::{
    hook_extensions, hook_extensions_for_backend,
};

mod replay;

/// Composition inputs over a lazy pool with no reachable database.
fn test_inputs(home: &Path) -> HookExtensionInputs {
    let pool = Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-hook-door-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool"),
    );
    let transcripts = TranscriptHost::new(Arc::clone(&pool), home.to_path_buf());
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let user_home = home.join("user-home");
    HookExtensionInputs {
        pool,
        hub: Uuid::from_u128(1),
        home: home.to_path_buf(),
        user_home: Some(user_home.clone()),
        environment: Vec::new(),
        observer: ObserverHost {
            user_home,
            archive_dir: transcripts.archive_root(None),
            transcript_permits: Arc::clone(transcripts.permits()),
            config,
            native_failures: Default::default(),
        },
        tools: NativeToolsSlot::default(),
        coordinator: Arc::new(SessionCoordinator::default()),
    }
}

async fn served(home: &Path) -> ServedDoor {
    let door = hook_extensions(test_inputs(home), &mut Extensions::default()).await;
    ServedDoor {
        door: Some(door),
        drain: None,
        dropped: false,
    }
}

#[tokio::test]
async fn native_hook_door_builds_one_shared_drain() {
    let home = tempfile::tempdir().expect("a temporary home");
    let door = hook_extensions_for_backend(
        test_inputs(home.path()),
        &mut Extensions::default(),
        None,
        RouteBackend::Native,
    )
    .await;

    let ctx = FamilyContext::unconfigured();
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut parts = ContextParts {
        publisher: ctx.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: home.path().to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::default(),
    };
    let mut lane_drain = None;
    let served = bind_drain_consumers(&ctx, &mut parts, door, |_, _, drain| {
        lane_drain = drain;
    });
    let lifecycle_drain = served
        .door
        .as_ref()
        .and_then(HookDoor::inbox_drain)
        .expect("Native builds an inbox drain");
    let lane_drain = lane_drain.as_deref().expect("lane receives the drain");
    let shutdown_drain = served
        .drain
        .as_deref()
        .expect("shutdown receives the drain");
    assert!(std::ptr::eq(lifecycle_drain, lane_drain));
    assert!(std::ptr::eq(lifecycle_drain, shutdown_drain));
    shutdown(Some(served)).await;
}

#[tokio::test]
async fn proxy_hook_door_builds_no_drain() {
    let home = tempfile::tempdir().expect("a temporary home");
    let door = hook_extensions_for_backend(
        test_inputs(home.path()),
        &mut Extensions::default(),
        None,
        RouteBackend::Proxy,
    )
    .await;

    assert!(door.inbox_drain().is_none(), "Proxy has no inbox drain");
    door.shutdown(AUDIT_DRAIN_BOUND).await;
}

/// A stopped runtime drops the spawned shutdown unrun, with the door still inside it. Without
/// the guard each drop would spawn the next until the stack ran out.
#[test]
fn a_door_dropped_on_a_stopped_runtime_spawns_one_shutdown() {
    let home = tempfile::tempdir().expect("a temporary home");
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let door = runtime.block_on(served(home.path()));
    let stopped = runtime.handle().clone();
    drop(runtime);

    let _entered = stopped.enter();
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(door))).is_ok());
}
