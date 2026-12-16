#[path = "../src/spawn_capability_recollect.rs"]
mod spawn_capability_recollect;

use std::cell::Cell;

pub use gobby_agents::spawn_model_compatibility;
use spawn_capability_recollect::check_spawn_model_after_recollect;
use spawn_model_compatibility::SpawnModelIncompatibility;

fn refusal() -> SpawnModelIncompatibility<'static> {
    SpawnModelIncompatibility {
        provider: "target",
        model: "example-model",
        compatible_providers: vec!["other"],
    }
}

#[tokio::test]
async fn accepted_model_does_not_recollect() {
    let checks = Cell::new(0);
    let recollections = Cell::new(0);

    let result = check_spawn_model_after_recollect(
        async || {
            checks.set(checks.get() + 1);
            Ok(())
        },
        async || {
            recollections.set(recollections.get() + 1);
            true
        },
    )
    .await;

    assert_eq!(result, Ok(()));
    assert_eq!((checks.get(), recollections.get()), (1, 0));
}

#[tokio::test]
async fn declined_recollection_keeps_initial_refusal() {
    let checks = Cell::new(0);
    let recollections = Cell::new(0);

    let result = check_spawn_model_after_recollect(
        async || {
            checks.set(checks.get() + 1);
            Err(refusal())
        },
        async || {
            recollections.set(recollections.get() + 1);
            false
        },
    )
    .await;

    assert_eq!(result, Err(refusal()));
    assert_eq!((checks.get(), recollections.get()), (1, 1));
}

#[tokio::test]
async fn attempted_recollection_rechecks_once() {
    let checks = Cell::new(0);
    let recollections = Cell::new(0);

    let result = check_spawn_model_after_recollect(
        async || {
            checks.set(checks.get() + 1);
            if recollections.get() == 0 {
                Err(refusal())
            } else {
                Ok(())
            }
        },
        async || {
            recollections.set(recollections.get() + 1);
            true
        },
    )
    .await;

    assert_eq!(result, Ok(()));
    assert_eq!((checks.get(), recollections.get()), (2, 1));
}
