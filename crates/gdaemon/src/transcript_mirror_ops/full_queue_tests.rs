//! Mirror calls behind a full worker queue: each waits a short time for a place.

use std::time::Duration;

use gobby_core::write_fence::WriteFence;
use tokio::sync::watch;

use super::*;
use crate::lifecycle::worker_ops::tests::{
    Answer, Rig, behind_a_full_queue, call_behind_a_full_queue, call_ops, fill_queue, leased_pool,
    rig,
};

/// A session-end flush and a turn completion each end after 5 s. One pass makes a call for
/// every text block, so the waits of all its calls together have to fit.
const PASS_BOUND: Duration = Duration::from_secs(5);

/// The mirror under test, and the lease its calls need for as long as they run.
fn mirror(rig: &Rig) -> (impl TranscriptMirror + use<>, WriteFence) {
    mirror_waiting(rig, None)
}

/// [`mirror`] with a configured wait.
fn mirror_waiting(
    rig: &Rig,
    setting: Option<&Value>,
) -> (impl TranscriptMirror + use<>, WriteFence) {
    let (pool, fence) = leased_pool();
    let ops = WorkerOps::new(watch::channel(Some(rig.ops.clone())).1);
    let mirror = WorkerTranscriptMirror::new(pool, ops).with_place_wait(setting);
    (mirror, fence)
}

fn order() -> Map<String, Value> {
    Map::from_iter([("transcript_block_index".to_owned(), json!(0))])
}

#[tokio::test(start_paused = true)]
async fn a_send_and_a_hold_wait_for_a_free_place_and_are_written_once() {
    let order = order();
    for op in ["mirror_session_message", "hold_transcript_message"] {
        let rig = rig(behind_a_full_queue([Answer::Reply(Value::Null)]));
        let (mirror, _lease) = mirror(&rig);
        let call = if op == "mirror_session_message" {
            mirror.mirror_session_message("session", "message", "text", Some(&order))
        } else {
            mirror.hold_transcript_message("session", "message", "text", &order)
        };

        let (answer, sent) = call_behind_a_full_queue(&rig, || {}, call).await;

        assert_eq!(answer, Ok(()), "{op}");
        assert_eq!(sent, [format!("communications.{op}")]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_queue_that_stays_full_ends_the_wait_early_and_is_named() {
    let rig = rig(behind_a_full_queue([]));
    let (mirror, _lease) = mirror(&rig);
    fill_queue(&rig).await;

    let begun = Instant::now();
    let refused = mirror
        .mirror_session_message("session", "message", "text", None)
        .await
        .expect_err("no place was free");
    let waited = begun.elapsed();

    assert!(waited > Duration::ZERO, "the call waited for a place");
    assert!(waited < PASS_BOUND, "waited {waited:?}");
    assert!(refused.to_string().contains("queue_full"), "{refused}");
    assert_eq!(call_ops(&rig), Vec::<String>::new());
}

/// Whatever is configured, a pass with many blocks waits less than its limit in total. A call
/// that finds nothing left of the wait still takes a place that is free.
#[tokio::test(start_paused = true)]
async fn the_waits_of_one_pass_stay_below_its_limit_for_every_setting() {
    for setting in [json!(0), json!(4000), json!(u64::MAX)] {
        let rig = rig(behind_a_full_queue([Answer::Reply(Value::Null)]));
        let (mirror, _lease) = mirror_waiting(&rig, Some(&setting));
        fill_queue(&rig).await;

        let pass = async {
            let begun = Instant::now();
            for _ in 0..12 {
                let refused = mirror.mirror_session_message("session", "message", "text", None);
                assert_eq!(refused.await, Err(MirrorError::QueueFull), "{setting}");
            }
            let waited = begun.elapsed();
            assert!(waited < PASS_BOUND, "{setting} waited {waited:?}");

            rig.worker.release();
            tokio::time::sleep(Duration::from_secs(1)).await;
            mirror
                .mirror_session_message("session", "message", "text", None)
                .await
        };
        assert_eq!(PassWaits::default().scope(pass).await, Ok(()), "{setting}");
        assert_eq!(call_ops(&rig), ["communications.mirror_session_message"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_lease_lost_while_waiting_for_a_place_sends_nothing() {
    let rig = rig(behind_a_full_queue([]));
    let (mirror, lease) = mirror(&rig);
    let call = mirror.mirror_session_message("session", "message", "text", None);

    let (answer, sent) = call_behind_a_full_queue(&rig, || lease.mark_lost(), call).await;

    assert_eq!(answer, Err(MirrorError::SeamUnavailable));
    assert_eq!(sent, Vec::<String>::new());
}
