//! A composer release whose lease is lost before its frame: the hold stays, and the caller is told.

use tokio::sync::watch;

use super::*;
use crate::lifecycle::worker_ops::tests::{Answer, Loss, call_around_loss, leased_pool, rig};

#[tokio::test(start_paused = true)]
async fn a_composer_release_sends_no_frame_after_the_lease_is_lost() {
    for loss in [None].into_iter().chain(Loss::ALL.map(Some)) {
        let rig = rig([
            Answer::Held(serde_json::Value::Null),
            Answer::Reply(json!("terminal")),
        ]);
        let (pool, fence) = leased_pool();
        let composer = WorkerComposer {
            pool: Arc::clone(&pool),
            worker: WorkerOps::new(watch::channel(Some(rig.ops.clone())).1),
        };

        let call = composer.release("session", None);
        let (released, sent) = call_around_loss(&rig, (&pool, &fence), loss, call).await;

        if loss.is_none() {
            assert_eq!(released.expect("the release answers"), "terminal");
            assert_eq!(sent, ["release_composer"]);
        } else {
            assert_eq!(sent, Vec::<String>::new(), "{loss:?}");
            let refused = released.expect_err("a lost lease refuses the release");
            assert_eq!(refused.class(), DomainErrorClass::Unavailable, "{loss:?}");
        }
    }
}
