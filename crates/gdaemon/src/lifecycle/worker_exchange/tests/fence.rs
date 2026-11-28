//! The stop fence on every frame (P9.1, P9.2) and the stop's drain cut (P9.4).

use super::*;

struct FencedRig {
    rig: Rig,
    fence: StopFlag,
}

fn fenced_rig(worker: &FakeWorker, fence: StopFlag) -> FencedRig {
    let (retire, retires) = mpsc::unbounded_channel();
    let session = WorkerSession::new(worker.generation()).expect("the generation is nonzero");
    let (driver, client) =
        ExchangeDriver::spawn_fenced(worker.clone(), session, retire, fence.clone());
    FencedRig {
        rig: Rig {
            driver,
            client,
            retires,
        },
        fence,
    }
}

fn lend_probe() -> Request<FakeWorker> {
    Request::Lend(lend(
        |channel: &mut FakeWorker, session: &mut WorkerSession| {
            Box::pin(async move {
                perform_recovery_invoke(channel, session, "probe.lent", json!({})).await
            })
        },
    ))
}

#[tokio::test(start_paused = true)]
async fn fenced_queued_requests_are_closed_with_no_frame() {
    let worker = FakeWorker::new(GENERATION);
    worker.delay(PROBE_OP, 5 * SECOND);
    let FencedRig { mut rig, fence } = fenced_rig(&worker, StopFlag::new());
    let in_flight = spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the in-flight invoke",
    ));
    assert!(began(&worker, 1).await, "the invoke is in flight");
    let queued = [
        spawn_reply(accept(
            &rig.client,
            start("7:alpha:1", None),
            "a queued start",
        )),
        spawn_reply(accept(
            &rig.client,
            invoke("probe.other"),
            "a queued invoke",
        )),
        spawn_reply(accept(&rig.client, lend_probe(), "a queued lend")),
    ];
    fence.set();

    let (outcome, _) = settled(in_flight).await;
    assert!(
        outcome.is_ok(),
        "the frame begun before the fence completes"
    );
    for reply in queued {
        let (outcome, _) = settled(reply).await;
        assert_eq!(
            outcome.err(),
            Some(ExchangeError::Closed),
            "a request dispatched after the fence is answered Closed"
        );
    }
    assert_eq!(
        worker.ops(),
        [PROBE_OP],
        "no frame is written after the fence"
    );
    assert!(
        retires(&mut rig.retires).is_empty(),
        "the fence retires nothing"
    );
    assert_eq!(
        rig.driver.state(),
        ExchangeState::Open,
        "the fence closes no admission"
    );
}

#[tokio::test(start_paused = true)]
async fn generation_fenced_before_ready_writes_no_frame() {
    let worker = FakeWorker::new(GENERATION);
    let fence = StopFlag::new();
    fence.set();
    let FencedRig { mut rig, .. } = fenced_rig(&worker, fence);
    let replies = [
        spawn_reply(accept(&rig.client, invoke(PROBE_OP), "an invoke")),
        spawn_reply(accept(&rig.client, poll("7:alpha:1"), "a poll")),
    ];
    for reply in replies {
        let (outcome, _) = settled(reply).await;
        assert_eq!(outcome.err(), Some(ExchangeError::Closed));
    }
    assert!(
        worker.frames().is_empty(),
        "a generation fenced at Ready writes nothing"
    );
    assert!(retires(&mut rig.retires).is_empty());
}

#[tokio::test(start_paused = true)]
async fn cleared_fence_serves_again() {
    let worker = FakeWorker::new(GENERATION);
    let FencedRig { rig, fence } = fenced_rig(&worker, StopFlag::new());
    fence.set();
    let (refused, _) = settled(spawn_reply(accept(&rig.client, invoke(PROBE_OP), "a call"))).await;
    assert_eq!(
        refused.err(),
        Some(ExchangeError::Closed),
        "the fenced call is refused"
    );
    fence.clear();
    let (served, _) = settled(spawn_reply(accept(&rig.client, invoke(PROBE_OP), "a call"))).await;
    assert_eq!(
        served.map(|delivered| delivered.reply).ok(),
        Some(json!({"op": PROBE_OP})),
        "an unhanded release lifts the fence and the generation serves again"
    );
    assert_eq!(worker.ops(), [PROBE_OP]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_against_dispatch_either_completes_or_refuses_each_frame() {
    for round in 0..50 {
        let worker = FakeWorker::new(GENERATION);
        let FencedRig { rig, fence } = fenced_rig(&worker, StopFlag::new());
        let senders: Vec<_> = (0..3)
            .map(|_| {
                let client = rig.client.clone();
                tokio::spawn(async move {
                    let mut outcomes = Vec::new();
                    for _ in 0..8 {
                        if let Ok(reply) = client.try_request(invoke(PROBE_OP)) {
                            outcomes.push(reply.await);
                        }
                        tokio::task::yield_now().await;
                    }
                    outcomes
                })
            })
            .collect();
        tokio::task::yield_now().await;
        fence.set();
        let mut answered = 0;
        for sender in senders {
            for outcome in sender.await.expect("the sender finishes") {
                match outcome {
                    Ok(_) => answered += 1,
                    Err(error) => assert_eq!(error, ExchangeError::Closed, "round {round}"),
                }
            }
        }
        assert_eq!(
            worker.frames().len(),
            answered,
            "round {round}: every written frame was answered"
        );
        let after = rig.client.try_request(invoke(PROBE_OP));
        let refused = match after {
            Ok(reply) => reply.await.err(),
            Err(error) => Some(error),
        };
        assert_eq!(
            refused,
            Some(ExchangeError::Closed),
            "round {round}: a dispatch after the fence is refused"
        );
        assert_eq!(
            worker.frames().len(),
            answered,
            "round {round}: and writes nothing"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn drain_by_cuts_the_in_flight_request_at_its_cut() {
    let worker = FakeWorker::new(GENERATION);
    worker.script(PROBE_OP, &[Answer::Wedged]);
    let mut rig = rig(&worker);
    let in_flight = spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the in-flight invoke",
    ));
    assert!(began(&worker, 1).await, "the invoke is in flight");

    let drain_at = Instant::now();
    let state = timeout(SETTLE, rig.driver.drain_by(drain_at + 2 * SECOND))
        .await
        .expect("drain_by ends");
    assert_eq!(
        state,
        ExchangeState::Retired,
        "a cut request retires the generation"
    );
    assert_eq!(
        Instant::now() - drain_at,
        2 * SECOND,
        "cut at the stop's cut"
    );
    let (outcome, _) = settled(in_flight).await;
    assert_eq!(outcome.err(), Some(ExchangeError::Unknown));
    assert!(worker.dropped(), "the cut exchange is dropped");
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
}

#[tokio::test(start_paused = true)]
async fn drain_by_answers_queued_requests_closed() {
    // Passes at red by design: a cut later than the in-flight reply behaves as `drain`.
    let worker = FakeWorker::new(GENERATION);
    worker.delay(PROBE_OP, SECOND);
    let mut rig = rig(&worker);
    let in_flight = spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the in-flight invoke",
    ));
    assert!(began(&worker, 1).await, "the invoke is in flight");
    let queued = spawn_reply(accept(
        &rig.client,
        invoke("probe.other"),
        "a queued invoke",
    ));

    let state = timeout(SETTLE, rig.driver.drain_by(Instant::now() + 10 * SECOND))
        .await
        .expect("drain_by ends");
    assert_eq!(
        state,
        ExchangeState::Closed,
        "an answered in-flight request ends Closed"
    );
    assert!(settled(in_flight).await.0.is_ok());
    assert_eq!(settled(queued).await.0.err(), Some(ExchangeError::Closed));
    assert_eq!(worker.ops(), [PROBE_OP]);
    assert!(retires(&mut rig.retires).is_empty());
}

#[tokio::test(start_paused = true)]
async fn dropped_drain_by_aborts_and_abandons_the_task() {
    // Passes at red by design: dropping the driver drops its control sender, which the task
    // reads as lease loss, so no path detaches the task (P9.4).
    let worker = FakeWorker::new(GENERATION);
    worker.script(PROBE_OP, &[Answer::Wedged]);
    let mut rig = rig(&worker);
    let in_flight = spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the in-flight invoke",
    ));
    assert!(began(&worker, 1).await, "the invoke is in flight");

    let drain = rig.driver.drain_by(Instant::now() + 20 * SECOND);
    assert!(
        timeout(SECOND, drain).await.is_err(),
        "the drain is still waiting when it is dropped"
    );
    let dropped_at = Instant::now();
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert_eq!(Instant::now(), dropped_at, "no time passed since the drop");
    assert!(
        worker.dropped(),
        "dropping the drain aborts the task at once"
    );
    assert_eq!(
        retires(&mut rig.retires),
        [retire(GENERATION)],
        "and abandons it with one Retire"
    );
    let (outcome, _) = settled(in_flight).await;
    assert_eq!(outcome.err(), Some(ExchangeError::Unknown));
}
