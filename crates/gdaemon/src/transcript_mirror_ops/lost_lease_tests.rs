//! A mirror call whose lease is lost before its frame: no session text leaves the daemon.

use tokio::sync::watch;

use super::*;
use crate::lifecycle::worker_ops::tests::{Answer, Loss, call_around_loss, leased_pool, rig};

#[tokio::test(start_paused = true)]
async fn session_text_is_not_mirrored_after_the_lease_is_lost() {
    for loss in [None].into_iter().chain(Loss::ALL.map(Some)) {
        let rig = rig([Answer::Held(Value::Null), Answer::Reply(Value::Null)]);
        let (pool, fence) = leased_pool();
        let mirror = WorkerTranscriptMirror::new(
            Arc::clone(&pool),
            WorkerOps::new(watch::channel(Some(rig.ops.clone())).1),
        );

        let call = mirror.mirror_session_message("session", "message", "text", None);
        let (mirrored, sent) = call_around_loss(&rig, (&pool, &fence), loss, call).await;

        if loss.is_none() {
            assert_eq!(mirrored, Ok(()));
            assert_eq!(sent, ["communications.mirror_session_message"]);
        } else {
            assert_eq!(sent, Vec::<String>::new(), "{loss:?}");
            assert_eq!(mirrored, Err(MirrorError::SeamUnavailable));
        }
    }
}
