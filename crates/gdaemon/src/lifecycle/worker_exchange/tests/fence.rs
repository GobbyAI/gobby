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
        ExchangeDriver::spawn_fenced(worker.clone(), session, retire, fence.clone(), QUEUE_DEPTH);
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
async fn fenced_queued_requests_are_refused_with_no_frame() {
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
            Some(ExchangeError::Fenced),
            "a request dispatched after the fence is answered Fenced"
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
        assert_eq!(outcome.err(), Some(ExchangeError::Fenced));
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
        Some(ExchangeError::Fenced),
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
                    Err(error) => assert_eq!(error, ExchangeError::Fenced, "round {round}"),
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
            Some(ExchangeError::Fenced),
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
    // Passed at red 23a by design, through the dropped control sender. Since green 23a-r3 the
    // driver keeps its task while it awaits, so the drop aborts and abandons it (P9.4).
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

const MS: Duration = Duration::from_millis(1);
/// Scheduling tolerance on a real clock, on top of each deadline under test. It is less than
/// any added wait could be, so a wait past the deadline fails the bound.
const TOLERANCE: Duration = Duration::from_millis(200);

/// Shuts `worker`'s gate from another thread. The gate opens when the sender is used or
/// dropped, so a failed assertion still frees the blocked worker thread.
fn shut_gate(worker: &FakeWorker) -> std::sync::mpsc::Sender<()> {
    let gate = Arc::clone(&worker.gate);
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (shut, is_shut) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let _held = gate.write();
        let _ = shut.send(());
        let _ = released.recv();
    });
    is_shut.recv().expect("the gate is shut");
    release
}

/// Waits on the real clock until the worker has read `count` frames.
async fn read_frames(worker: &FakeWorker, count: usize) -> bool {
    timeout(5 * SECOND, async {
        while worker.frames().len() < count {
            sleep(MS).await;
        }
    })
    .await
    .is_ok()
}

/// A driver task blocked inside its poll, where an abort cannot reach it.
async fn blocked_rig(worker: &FakeWorker) -> (Rig, std::sync::mpsc::Sender<()>) {
    worker.script(PROBE_OP, &[Answer::Blocked]);
    let gate = shut_gate(worker);
    let rig = rig(worker);
    drop(spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the blocked invoke",
    )));
    assert!(read_frames(worker, 1).await, "the invoke is in flight");
    (rig, gate)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_by_leaves_a_task_its_abort_cannot_reach() {
    let worker = FakeWorker::new(GENERATION);
    let (mut rig, gate) = blocked_rig(&worker).await;

    let cut = Instant::now() + 200 * MS;
    let state = timeout(5 * SECOND, rig.driver.drain_by(cut)).await;
    let returned = Instant::now();
    drop(gate);
    assert_eq!(
        state.ok(),
        Some(ExchangeState::Retired),
        "drain_by returns without the blocked task"
    );
    assert!(
        returned >= cut + 250 * MS,
        "the task had its 250 ms past the cut"
    );
    assert!(
        returned <= cut + 250 * MS + TOLERANCE,
        "drain_by abandons the task at cut + 250 ms with no further wait: returned {:?} past \
         the cut",
        returned - cut
    );
    assert_eq!(
        retires(&mut rig.retires),
        [retire(GENERATION)],
        "and is abandoned with one Retire"
    );
}

/// Drops the stop `$stop` makes of the driver 300 ms in, before any of its join deadlines,
/// while the gate still holds the driver task inside its poll. The dropped stop must abort and
/// abandon the task itself.
macro_rules! assert_dropped_stop_abandons {
    ($stop:expr) => {{
        let worker = FakeWorker::new(GENERATION);
        let (mut rig, gate) = blocked_rig(&worker).await;
        let stop: fn(ExchangeDriver) -> std::pin::Pin<Box<dyn Future<Output = ExchangeState>>> =
            $stop;
        assert!(
            timeout(300 * MS, stop(rig.driver)).await.is_err(),
            "the caller drops the stop before its join deadline"
        );
        assert_eq!(
            read(&rig.client.state),
            ExchangeState::Retired,
            "the dropped stop retired the generation while the task is still blocked"
        );
        assert_eq!(
            retires(&mut rig.retires),
            [retire(GENERATION)],
            "and sent its one Retire"
        );
        drop(gate);
    }};
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_by_dropped_before_its_deadline_abandons_a_blocked_task() {
    assert_dropped_stop_abandons!(|driver| Box::pin(driver.drain_by(Instant::now() + 2 * SECOND)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_dropped_abandons_a_blocked_task() {
    assert_dropped_stop_abandons!(|driver| Box::pin(driver.drain()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lease_lost_dropped_before_its_bound_abandons_a_blocked_task() {
    assert_dropped_stop_abandons!(|driver| Box::pin(driver.lease_lost()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_by_dropped_just_past_its_deadline_has_abandoned_the_task() {
    let worker = FakeWorker::new(GENERATION);
    let (mut rig, gate) = blocked_rig(&worker).await;

    // The caller's own reap ends just after drain_by's deadline and drops it there.
    let cut = Instant::now() + 200 * MS;
    let _ = tokio::time::timeout_at(cut + 250 * MS + 100 * MS, rig.driver.drain_by(cut)).await;
    drop(gate);
    assert_eq!(
        retires(&mut rig.retires),
        [retire(GENERATION)],
        "the abandonment due at cut + 250 ms was not cancelled by the caller's drop"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lease_lost_leaves_a_task_its_abort_cannot_reach() {
    let worker = FakeWorker::new(GENERATION);
    let (mut rig, gate) = blocked_rig(&worker).await;

    let lost_at = Instant::now();
    let state = timeout(10 * SECOND, rig.driver.lease_lost()).await;
    let returned = Instant::now();
    drop(gate);
    assert_eq!(
        state.ok(),
        Some(ExchangeState::Retired),
        "lease_lost returns without the blocked task"
    );
    assert!(
        returned >= lost_at + LEASE_LOSS_BOUND,
        "the task had its lease-loss bound"
    );
    assert!(
        returned <= lost_at + LEASE_LOSS_BOUND + TOLERANCE,
        "lease_lost abandons the task at its 5 s bound with no further wait: returned {:?} \
         after the loss",
        returned - lost_at
    );
    assert_eq!(
        retires(&mut rig.retires),
        [retire(GENERATION)],
        "and is abandoned with one Retire"
    );
}

/// A driver task's core at `state`, with the receiver of the Retires it sends itself.
fn core_at(state: ExchangeState) -> (Core<FakeWorker>, mpsc::UnboundedReceiver<Retire>) {
    let (_queue_tx, queue) = mpsc::channel(QUEUE_DEPTH);
    let (_control_tx, control) = watch::channel(Control::Run);
    let (retire, retires) = mpsc::unbounded_channel();
    let core = Core {
        generation: GENERATION,
        queue,
        control,
        state: Arc::new(Mutex::new(state)),
        retire,
        fence: StopFlag::new(),
        frames: 0,
        in_flight: Arc::default(),
    };
    (core, retires)
}

#[test]
fn no_state_write_moves_a_retired_exchange() {
    for next in [
        ExchangeState::Open,
        ExchangeState::Draining,
        ExchangeState::Closed,
    ] {
        let state: SharedState = Arc::new(Mutex::new(ExchangeState::Retired));
        write(&state, next);
        assert_eq!(
            read(&state),
            ExchangeState::Retired,
            "a write of {next:?} leaves Retired terminal"
        );
    }
}

/// The task read Open at a drain on one thread while the stop, on another, aborted it and its
/// abandon retired the generation. Abort does not preempt the running poll, so the task's
/// drain write and its ambiguous end come after the abandon.
#[test]
fn a_poll_that_outlives_the_abandon_cannot_reopen_or_retire_the_generation_again() {
    let (mut core, mut own) = core_at(ExchangeState::Open);
    assert!(mark_retired(&core.state), "the abandon retires first");

    core.close_admission(ExchangeState::Draining);
    assert_eq!(
        read(&core.state),
        ExchangeState::Retired,
        "the drain write after the abandon leaves the generation Retired"
    );
    assert_eq!(
        core.retire_generation(None, "ambiguous outcome"),
        ExchangeState::Retired
    );
    assert!(
        own.try_recv().is_err(),
        "the abandon's Retire stays the generation's only one"
    );
}
