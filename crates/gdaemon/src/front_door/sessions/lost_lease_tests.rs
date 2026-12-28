//! A composer release whose lease is lost before its frame: the hold stays, and the caller is told.
//! A release that finds the worker's queue full waits for a place until its deadline, and a stop, a
//! lost lease or a replaced worker ends that wait without a frame.

use std::time::Duration;

use gobby_core::write_fence::WriteFence;
use tokio::sync::watch;

use super::*;
use crate::lifecycle::worker_exchange::QUEUE_DEPTH;
use crate::lifecycle::worker_ops::tests::{
    Answer, FakeWorker, Loss, Rig, call_around_loss, fill_queue, leased_pool, queue_one,
    refuses_a_place, rig, rig_at, settle,
};
use crate::lifecycle::worker_ops::{MIN_WRITE_BUDGET, WorkerOpClient};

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

        let call = composer.ask("session", None);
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

type Release<'a> = BoxFut<'a, Result<String, DomainError>>;

fn composer_on(
    pool: &Arc<Pool>,
    worker: watch::Receiver<Option<WorkerOpClient<FakeWorker>>>,
) -> WorkerComposer<FakeWorker> {
    WorkerComposer {
        pool: Arc::clone(pool),
        worker: WorkerOps::new(worker),
    }
}

/// How many release frames the worker was sent, once it has no work left.
async fn release_frames(rig: &Rig) -> usize {
    settle().await;
    let ops = rig.worker.ops();
    ops.iter().filter(|op| *op == "release_composer").count()
}

/// Fills the queue and starts `call` on it. No place is free before, during or after its first
/// tries, so a call that is still pending was refused a place and is waiting for one.
async fn wait_for_a_place(rig: &Rig, call: &mut Release<'_>) {
    fill_queue(rig).await;
    let answered = tokio::time::timeout(Duration::from_millis(200), call.as_mut()).await;
    assert!(answered.is_err(), "a full queue refused the release");
    assert!(refuses_a_place(rig), "no place came free");
}

fn assert_unavailable(answer: Result<String, DomainError>, case: &str) {
    let refused = answer.expect_err("the release is refused");
    assert_eq!(refused.class(), DomainErrorClass::Unavailable, "{case}");
}

#[tokio::test(start_paused = true)]
async fn a_composer_release_waits_for_a_place_and_sends_one_frame() {
    let mut answers = vec![Answer::Held(Value::Null)];
    answers.extend(vec![Answer::Reply(Value::Null); QUEUE_DEPTH]);
    answers.push(Answer::Reply(json!("terminal")));
    let rig = rig(answers);
    let (pool, _fence) = leased_pool();
    let composer = composer_on(&pool, watch::channel(Some(rig.ops.clone())).1);

    let mut call: Release<'_> = Box::pin(composer.ask("session", None));
    wait_for_a_place(&rig, &mut call).await;
    rig.worker.release();

    assert_eq!(call.await.expect("the release answers"), "terminal");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(release_frames(&rig).await, 1);
}

#[tokio::test(start_paused = true)]
async fn a_composer_release_whose_caller_leaves_while_it_waits_sends_no_frame() {
    let rig = rig([Answer::Held(Value::Null)]);
    let (pool, _fence) = leased_pool();
    let composer = composer_on(&pool, watch::channel(Some(rig.ops.clone())).1);

    let mut call: Release<'_> = Box::pin(composer.ask("session", None));
    wait_for_a_place(&rig, &mut call).await;
    drop(call);
    rig.worker.release();

    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(release_frames(&rig).await, 0);
}

#[tokio::test(start_paused = true)]
async fn a_composer_release_without_a_place_is_refused_at_its_deadline() {
    // A place that comes free too late for a frame changes nothing.
    for freed_late in [false, true] {
        let rig = rig([Answer::Held(Value::Null), Answer::Held(Value::Null)]);
        let (pool, _fence) = leased_pool();
        let composer = composer_on(&pool, watch::channel(Some(rig.ops.clone())).1);

        let started = Instant::now();
        let deadline = started + INVOKE_DEADLINE;
        let mut call: Release<'_> = Box::pin(composer.ask("session", None));
        wait_for_a_place(&rig, &mut call).await;
        // The exchange cuts a held frame at the same bound, so a second one takes over. Its place
        // is taken again before the release can try.
        tokio::time::sleep(Duration::from_secs(90)).await;
        rig.worker.release();
        settle().await;
        queue_one(&rig).await;
        assert!(refuses_a_place(&rig), "no place came free");

        let shortly_before = deadline - MIN_WRITE_BUDGET * 3 / 4;
        let early = tokio::time::timeout_at(shortly_before, call.as_mut()).await;
        assert!(early.is_err(), "refused before the deadline: {early:?}");
        if freed_late {
            rig.worker.release();
        }
        let answer = call.await;
        let waited = started.elapsed();
        if !freed_late {
            rig.worker.release();
        }

        assert_eq!(release_frames(&rig).await, 0, "{freed_late}");
        assert_unavailable(answer, "the deadline passed");
        if !freed_late {
            assert!(waited >= INVOKE_DEADLINE, "{waited:?}");
        }
        assert!(
            waited < INVOKE_DEADLINE + Duration::from_millis(10),
            "{waited:?}"
        );
    }
}

/// `end` runs while the release waits. With the queue still full the wait ends at the next try,
/// and with a place free at that try no frame is sent.
async fn assert_ends_the_wait(case: &str, end: impl Fn(&Rig, &Pool, &WriteFence)) {
    for place_free in [true, false] {
        let rig = rig([Answer::Held(Value::Null)]);
        let (pool, fence) = leased_pool();
        let composer = composer_on(&pool, watch::channel(Some(rig.ops.clone())).1);

        let mut call: Release<'_> = Box::pin(composer.ask("session", None));
        wait_for_a_place(&rig, &mut call).await;
        end(&rig, &pool, &fence);
        let ended = Instant::now();
        if place_free {
            rig.worker.release();
            settle().await;
        }
        let answer = call.await;
        let waited = ended.elapsed();
        if !place_free {
            rig.worker.release();
        }

        assert_eq!(release_frames(&rig).await, 0, "{case}");
        assert_unavailable(answer, case);
        assert!(waited < Duration::from_millis(100), "{case}: {waited:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_lease_lost_while_a_composer_release_waits_sends_no_frame() {
    assert_ends_the_wait("lost", |_, _, fence| fence.mark_lost()).await;
    assert_ends_the_wait("lost and revoked", |_, pool, fence| {
        fence.mark_lost();
        pool.revoke_fence();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_begun_while_a_composer_release_waits_sends_no_frame() {
    assert_ends_the_wait("stop", |rig, _, _| rig.stop.set()).await;
}

#[tokio::test(start_paused = true)]
async fn a_worker_replaced_while_a_composer_release_waits_gets_no_frame() {
    let old = rig([Answer::Held(Value::Null)]);
    let new = rig_at(old.ops.generation() + 1, []);
    let (pool, _fence) = leased_pool();
    let (attach, attached) = watch::channel(Some(old.ops.clone()));
    let composer = composer_on(&pool, attached);

    let mut call: Release<'_> = Box::pin(composer.ask("session", None));
    wait_for_a_place(&old, &mut call).await;
    attach.send_replace(Some(new.ops.clone()));
    old.worker.release();
    old.driver.drain().await;
    let answer = call.await;

    settle().await;
    let sent = [old.worker.ops(), new.worker.ops()].concat();
    assert!(!sent.contains(&"release_composer".to_owned()), "{sent:?}");
    assert_unavailable(answer, "replaced");
}
