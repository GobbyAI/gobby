use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use gobby_agents::runs::completion::CompletionHandoff;
use gobby_core::write_fence::WriteFence;
use serde_json::json;
use tokio::sync::{Notify, Semaphore};
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

use super::revoke::Captured;
use super::revoke_hub::Hub;
use super::{
    EXISTING_OP, HubPorts, OTHER_RUN, PendingRead, RUN, RereadFailed, Rereads, attached,
    completion_delivery, existing, existing_frame, pool, recovered,
};
use crate::lifecycle::worker_ops::tests::{Answer, rig};

#[tokio::test(start_paused = true)]
async fn a_late_completion_that_delivered_is_not_written_twice() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual exchange time only
    let worker = rig([Answer::Held(json!(true)), Answer::Reply(json!(true))]);
    let pending = Rereads::answering([Ok(1), Ok(0)]);
    let (delivery, stop) = completion_delivery(attached(&worker), pending.read(), recovered());
    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(36)).await;
    let during = (
        worker.worker.frames(),
        pending.calls(),
        worker.queued_requests(),
    );
    worker.worker.release();
    sleep(Duration::from_secs(8)).await;
    let after = (worker.worker.frames(), pending.calls());
    stop.stop().await;

    assert_eq!(during, (vec![existing_frame(RUN)], vec![RUN], 0));
    assert_eq!(after, (vec![existing_frame(RUN)], vec![RUN, RUN]));
}

#[tokio::test(start_paused = true)]
async fn a_late_completion_error_with_pending_subscribers_is_written_once_more() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual exchange and retry time only
    let worker = rig([
        Answer::HeldError("op_failed", "initial delivery failed"),
        Answer::Reply(json!(true)),
    ]);
    let pending = Rereads::answering([Ok(1), Ok(1), Ok(0)]);
    let (delivery, stop) = completion_delivery(attached(&worker), pending.read(), recovered());
    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(36)).await;
    let during = (
        worker.worker.frames(),
        pending.calls(),
        worker.queued_requests(),
    );
    worker.worker.release();
    sleep(Duration::from_secs(12)).await;
    let after = (worker.worker.frames(), pending.calls());
    stop.stop().await;

    assert_eq!(during, (vec![existing_frame(RUN)], vec![RUN], 0));
    assert_eq!(after, (vec![existing_frame(RUN); 2], vec![RUN; 3]));
}

#[tokio::test]
async fn a_wedged_completion_retires_at_the_exchange_bound_and_leaves_the_subscriber() -> Result<()>
{
    // test-quality: allow SLEEP_IN_TEST -- all sleeps follow the explicit pause of the Tokio clock
    let hub = Hub::new().await?;
    hub.seed_completion(RUN, Uuid::new_v4(), json!({})).await?;
    let durable_pending = hub.pending();
    assert_eq!(durable_pending(RUN).await, Ok(1));
    // Read the durable row outside paused time so database socket scheduling does not drive
    // the exchange clock. Both in-exchange reads report the same count observed in the hub.
    tokio::time::pause();
    let received = Arc::new(OnceLock::new());
    let mut worker = rig([Answer::TimestampedWedge(Arc::clone(&received))]);
    let pending = Rereads::answering([Ok(1), Ok(1), Ok(1)]);
    let (delivery, stop) = completion_delivery(attached(&worker), pending.read(), recovered());
    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(36)).await;
    let premature_retire = worker
        .retires
        .try_recv()
        .ok()
        .map(|request| request.generation);
    let during = (
        worker.worker.frames(),
        pending.calls(),
        worker.queued_requests(),
    );
    let retired = timeout(Duration::from_secs(25), worker.retires.recv()).await;
    let retired_at = received.get().map(Instant::elapsed);
    sleep(Duration::from_secs(6)).await;
    let after = (worker.worker.frames(), pending.calls());
    stop.stop().await;
    tokio::time::resume();

    assert_eq!(durable_pending(RUN).await, Ok(1));
    assert_eq!(
        premature_retire, None,
        "caller deadline must not retire the worker"
    );
    assert_eq!(during, (vec![existing_frame(RUN)], vec![RUN], 0));
    assert!(
        matches!(retired, Ok(Some(_))),
        "the exchange bound must retire"
    );
    let retired_at = retired_at.expect("the worker read the wedged frame");
    // The paused Tokio timer wheel can round the deadline up to its next tick.
    assert!(
        (Duration::from_secs(60)..=Duration::from_millis(60_005)).contains(&retired_at),
        "exchange retired {retired_at:?} after frame receipt"
    );
    assert_eq!(after, (vec![existing_frame(RUN)], vec![RUN, RUN]));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn lease_loss_during_a_late_completion_prevents_the_followup_write() -> Result<()> {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual exchange time only
    let worker = rig([Answer::Held(json!(true)), Answer::Reply(json!(true))]);
    let pending = Rereads::answering([Ok(1), Ok(1), Ok(1)]);
    let lease_pool = pool("postgresql://unused@127.0.0.1/unused")?;
    let fence = WriteFence::new("completion-late-loss", 1);
    lease_pool.rebind_fence(fence.clone());
    let ports = HubPorts {
        pool: Some(lease_pool),
        ..pending.read()
    };
    let (delivery, stop) = completion_delivery(attached(&worker), ports, recovered());
    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(36)).await;
    fence.mark_lost();
    worker.worker.release();
    sleep(Duration::from_secs(8)).await;
    let frames = worker.worker.frames();
    stop.stop().await;

    assert_eq!(
        frames,
        vec![existing_frame(RUN)],
        "a stale completion wrote again"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn another_completion_can_deliver_while_a_late_completion_rereads() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual exchange time only
    let reads = Arc::new(AtomicUsize::new(0));
    let rereading = Arc::new(Notify::new());
    let allow_read = Arc::new(Semaphore::new(0));
    let pending: PendingRead = {
        let rereading = Arc::clone(&rereading);
        Arc::new(move |run| {
            let reads = Arc::clone(&reads);
            let rereading = Arc::clone(&rereading);
            let allow_read = Arc::clone(&allow_read);
            Box::pin(async move {
                if run != RUN {
                    return Ok(0);
                }
                if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Ok(1);
                }
                rereading.notify_one();
                let _permit = allow_read
                    .acquire()
                    .await
                    .expect("fixture read gate stays open");
                Ok(0)
            })
        })
    };
    let worker = rig([
        Answer::Held(json!(true)),
        Answer::Reply(json!(true)),
        Answer::Reply(json!(true)),
    ]);
    let ports = HubPorts {
        pending,
        ..Rereads::default().read()
    };
    let (delivery, stop) = completion_delivery(attached(&worker), ports, recovered());
    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(31)).await;
    worker.worker.release();
    timeout(Duration::from_secs(10), rereading.notified())
        .await
        .expect("the first completion reached its second read");

    assert_eq!(
        delivery.deliver_completion(existing(OTHER_RUN)).await,
        Ok(())
    );
    sleep(Duration::from_secs(3)).await;
    let after = worker.worker.frames();
    stop.stop().await;

    assert!(
        after.contains(&existing_frame(OTHER_RUN)),
        "the second read blocked an unrelated completion"
    );
    assert_eq!(after, vec![existing_frame(RUN), existing_frame(OTHER_RUN)]);
}

#[tokio::test(start_paused = true)]
async fn a_late_completion_with_a_still_pending_retry_logs_once_and_stops_writing() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual exchange and retry time only
    let (logs, _capture) = Captured::start();
    let worker = rig([Answer::Held(json!(true)), Answer::Reply(json!(true))]);
    let pending = Rereads::answering([Ok(1), Ok(1), Ok(1), Ok(1)]);
    let (delivery, stop) = completion_delivery(attached(&worker), pending.read(), recovered());
    let handoff = CompletionHandoff::Existing {
        run_id: RUN,
        message: Some("fixture-private-completion-message".to_owned()),
    };
    assert_eq!(delivery.deliver_completion(handoff).await, Ok(()));
    sleep(Duration::from_secs(36)).await;
    worker.worker.release();
    sleep(Duration::from_secs(20)).await;
    let frames = worker.worker.ops();
    let reads = pending.calls();
    stop.stop().await;

    let errors = logs.completion_errors();
    assert_eq!(
        errors.len(),
        1,
        "one error for the waiting subscriber: {errors:?}"
    );
    assert!(errors[0].contains(&format!("completion_id={RUN}")));
    assert!(errors[0].contains("pending_subscribers=1"));
    assert!(!errors[0].contains("fixture-private-completion-message"));
    assert_eq!(frames, [EXISTING_OP, EXISTING_OP]);
    assert_eq!(reads, vec![RUN; 3]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_count_after_a_late_reply_is_retried_before_another_write() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual exchange and retry time only
    let worker = rig([Answer::Held(json!(true)), Answer::Reply(json!(true))]);
    let pending = Rereads::answering([Ok(1), Err(RereadFailed), Ok(1), Ok(0)]);
    let (delivery, stop) = completion_delivery(attached(&worker), pending.read(), recovered());
    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(36)).await;
    worker.worker.release();
    sleep(Duration::from_secs(1)).await;
    assert_eq!(worker.worker.frames(), [existing_frame(RUN)]);
    assert_eq!(pending.calls(), [RUN, RUN]);

    sleep(Duration::from_secs(20)).await;
    assert_eq!(worker.worker.frames(), vec![existing_frame(RUN); 2]);
    assert_eq!(pending.calls(), [RUN; 4]);
    stop.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_count_after_the_retry_is_logged_once() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual exchange and retry time only
    let (logs, _capture) = Captured::start();
    let worker = rig([Answer::Held(json!(true)), Answer::Reply(json!(true))]);
    let pending = Rereads::answering([Ok(1), Ok(1), Err(RereadFailed)]);
    let (delivery, stop) = completion_delivery(attached(&worker), pending.read(), recovered());
    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(36)).await;
    worker.worker.release();
    sleep(Duration::from_secs(20)).await;
    assert_eq!(worker.worker.frames(), vec![existing_frame(RUN); 2]);
    assert_eq!(pending.calls(), [RUN; 3]);
    stop.stop().await;

    let errors = logs.completion_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains(&format!("completion_id={RUN}")));
    assert!(errors[0].contains("subscribers could not be counted"));
}
