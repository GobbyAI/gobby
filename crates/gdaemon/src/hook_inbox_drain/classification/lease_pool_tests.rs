use super::BarrierClassifier;
use crate::native_pools::ActiveLeasePool;
use gobby_core::family::{FamilyContext, lifecycle::SpawnKind};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::recovery_step::{DrainFields, NativeRecoveryStep, StepInput};
use std::{sync::Arc, time::Duration};

fn unused_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://fixture@127.0.0.1:1/fixture",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )
        .expect("build lazy pool"),
    )
}

#[tokio::test]
async fn classifier_follows_the_published_lease_pool_and_refuses_between_lifetimes() {
    let slot = Arc::new(ActiveLeasePool::default());
    let classifier = BarrierClassifier(Arc::clone(&slot));
    let first = unused_pool();
    let binding = slot.bind(Arc::clone(&first));
    assert!(Arc::ptr_eq(&slot.get().expect("first active pool"), &first));
    drop(binding);
    let drain = DrainFields {
        replayed: 0,
        timed_out: false,
        unresolved_run_ids: Vec::new(),
        unresolved_session_ids: Vec::new(),
        residue_hook_count: 0,
        live_hook_count: 0,
        receipt_count: 0,
    };
    let result = classifier
        .run(
            &FamilyContext::unconfigured(),
            StepInput {
                spawn: SpawnKind::Respawn,
                restart_horizon_ms: 0,
                drain: Some(&drain),
                outcome: None,
                barrier: None,
                barrier_complete: None,
            },
        )
        .await;
    assert!(
        result.is_err(),
        "classification must refuse without a lease pool"
    );

    let next = unused_pool();
    let binding = slot.bind(Arc::clone(&next));
    assert!(Arc::ptr_eq(&slot.get().expect("next active pool"), &next));
    drop(binding);
    assert!(slot.get().is_none());
}
