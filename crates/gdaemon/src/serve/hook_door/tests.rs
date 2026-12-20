use std::path::Path;

use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use uuid::Uuid;

use super::*;

/// A composed door over a pool that reaches no database.
async fn served(home: &Path) -> ServedDoor {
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
    let door = hook_extensions(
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
            coordinator: Arc::new(
                gobby_ingress::sessions::coordinator::SessionCoordinator::default(),
            ),
        },
        &mut Extensions::default(),
    )
    .await;
    ServedDoor {
        door: Some(door),
        drain: None,
        dropped: false,
    }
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
    drop(door);
}
