use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Instant as StdInstant;

use tokio::sync::watch;
use uuid::Uuid;

use super::*;
use crate::lifecycle::worker_ops::tests::{Answer, rig};

const COMMIT: &str = "3333333333333333333333333333333333333333";

/// Refreshes two landed edits and one landed deletion of `checkout`.
async fn refresh(owner: &dyn LandedIndex, checkout: &Path) {
    let paths = ["dir/edited.rs", "gone.rs", "top.rs"]
        .map(str::to_owned)
        .into_iter()
        .collect::<BTreeSet<_>>();
    owner
        .refresh(LandedPaths {
            checkout,
            project: Uuid::from_u128(1),
            commit: COMMIT,
            paths: &paths,
        })
        .await;
}

#[tokio::test]
async fn a_native_trigger_takes_every_landed_path_and_the_worker_none() {
    let checkout = tempfile::tempdir().expect("checkout");
    std::fs::create_dir(checkout.path().join("dir")).expect("folder");
    for file in ["dir/edited.rs", "top.rs"] {
        std::fs::write(checkout.path().join(file), "fn landed() {}\n").expect("landed file");
    }
    let worker = rig([Answer::Reply(json!({"queued": true}))]);
    let trigger = Arc::new(EditTrigger::new());
    let owner = bind(
        Some(Arc::clone(&trigger)),
        WorkerOps::new(watch::channel(Some(worker.ops.clone())).1),
    );

    refresh(&*owner, checkout.path()).await;

    let mut batches = Vec::new();
    trigger.tick_at(StdInstant::now(), true, |batch| batches.push(batch));
    assert_eq!(batches.len(), 1, "one batch for the checkout");
    assert_eq!(
        batches[0].root,
        checkout.path().canonicalize().expect("canonical checkout")
    );
    assert_eq!(
        batches[0].files,
        ["dir/edited.rs", "gone.rs", "top.rs"].map(PathBuf::from)
    );
    assert!(worker.worker.ops().is_empty());
}

#[tokio::test]
async fn without_a_native_trigger_the_worker_still_refreshes_landed_paths() {
    let worker = rig([Answer::Reply(json!({"queued": true}))]);
    let owner = bind(
        None,
        WorkerOps::new(watch::channel(Some(worker.ops.clone())).1),
    );

    refresh(&*owner, Path::new("/nonexistent/checkout")).await;

    assert_eq!(
        worker.worker.frames(),
        [(
            "refresh_landed_index".to_owned(),
            json!({
                "project_id": Uuid::from_u128(1),
                "commit": COMMIT,
                "paths": ["dir/edited.rs", "gone.rs", "top.rs"],
            })
        )]
    );
}
