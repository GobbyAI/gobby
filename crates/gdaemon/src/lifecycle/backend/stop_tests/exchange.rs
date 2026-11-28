//! The exchange through a stop (W0 to W3): the fence on every frame after `begin`, SIGTERM that
//! does not wait for an in-flight call, that call's three endings, the worker deadline measured
//! from SIGTERM, and the group sweep.

use super::*;

/// Starts one `WorkerOps` call of the sandbox op and waits until its frame reached spawn 1.
async fn in_flight(
    ops: &WorkerOps,
    home: &Path,
) -> tokio::task::JoinHandle<Result<Value, OpError>> {
    let before = frames(home, 1, SANDBOX);
    let call = queued(ops);
    assert!(
        wait_until(ADMIT_WAIT, || frames(home, 1, SANDBOX) > before).await,
        "the call's frame reached the worker"
    );
    call
}

/// Starts one `WorkerOps` call of the sandbox op without waiting for its frame.
fn queued(ops: &WorkerOps) -> tokio::task::JoinHandle<Result<Value, OpError>> {
    let handle = ops.clone();
    tokio::spawn(async move {
        handle
            .invoke(SANDBOX, json!({}), Instant::now() + OP_DEADLINE)
            .await
    })
}

/// A script whose sandbox op is held by `action` and whose SIGTERM handler does `on_sigterm`.
fn held(action: Value, on_sigterm: Value) -> Value {
    let mut script = json!({ "periodic_groups": [FREE_A, FREE_B], "on_sigterm": on_sigterm });
    script[SANDBOX] = action;
    script
}

fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).expect("the bound fits")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_flight_op_at_w0_gets_the_worker_reply() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    // The op's reply is held past the SIGTERM, and the worker exits only after it replies.
    let script = held(json!({ "hold_ms": 1500 }), json!({ "exit_after_ms": 3000 }));
    let mut supervisor = stop_supervisor(&home, &script);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, reply) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let call = in_flight(&ops, &home).await;
            commit(&control, http_stop());
            call.await.expect("the caller's task finishes")
        })
        .await;
    assert_eq!(
        exit.expect("the lifetime ends cleanly"),
        SupervisorExit::Stopped
    );
    assert_eq!(
        reply,
        Ok(json!(0)),
        "the in-flight caller gets the worker's own reply"
    );
    let (Some(sigterm), Some(replied)) = (sigterm_ms(&home, 1), record_ms(&home, "reply", SANDBOX))
    else {
        panic!("the worker recorded its SIGTERM and its reply");
    };
    assert!(
        sigterm < replied,
        "SIGTERM reached the worker while the frame was in flight ({sigterm} >= {replied})"
    );
}

/// What each call around a stop answered.
struct Fenced {
    in_flight: Result<Value, OpError>,
    queued: Result<Value, OpError>,
    during_w2: Result<Value, OpError>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_frame_reaches_the_worker_after_w0() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let script = held(json!({ "hold_ms": 1500 }), json!({ "exit_after_ms": 3000 }));
    let mut supervisor = stop_supervisor(&home, &script);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, seen) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let first = in_flight(&ops, &home).await;
            let second = queued(&ops);
            // The second call is queued behind the first's held reply, or not yet queued; after
            // begin, either way, it writes no frame.
            commit(&control, http_stop());
            life.wait(SPAWN_WAIT, || sigterm_of(&home, 1).is_some())
                .await;
            let during_w2 = ops
                .invoke(SANDBOX, json!({}), Instant::now() + OP_DEADLINE)
                .await;
            Fenced {
                in_flight: first.await.expect("the first caller finishes"),
                queued: second.await.expect("the second caller finishes"),
                during_w2,
            }
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert_eq!(
        seen.in_flight,
        Ok(json!(0)),
        "the frame begun before begin completes"
    );
    assert_eq!(
        seen.queued,
        Err(OpError::Channel),
        "the call queued at begin is refused"
    );
    assert_eq!(
        seen.during_w2,
        Err(OpError::Channel),
        "a call during W2 is refused"
    );
    assert_eq!(
        frames(&home, 1, SANDBOX),
        1,
        "no frame reached the worker after begin: {:?}",
        spawn_ops(&home, 1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_sent_at_once_with_an_exchange_in_flight() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let script = held(json!({ "hold_ms": 3000 }), json!({ "exit_after_ms": 3500 }));
    let mut supervisor = stop_supervisor(&home, &script);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, committed) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let call = in_flight(&ops, &home).await;
            let committed = commit(&control, signal_request());
            let _ = call.await;
            committed
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    let bound = ms(Duration::from_millis(50) + HANDLER_SLACK);
    let sigterm = sigterm_ms(&home, 1);
    assert!(
        sigterm.is_some_and(|sigterm| sigterm.saturating_sub(committed.ms) <= bound),
        "SIGTERM reached the worker within 50 ms of the hand-off: {sigterm:?} vs {}",
        committed.ms
    );
    assert!(
        sigterm
            .zip(record_ms(&home, "reply", SANDBOX))
            .is_some_and(|(term, reply)| term < reply),
        "SIGTERM did not wait for the held reply"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_flight_op_at_sigterm_gets_aborted_reply_and_worker_exits_inside_deadline() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let wait = Duration::from_secs(5);
    let script = held(
        json!({ "abort_on_sigterm": true }),
        json!({ "exit_after_ms": 500 }),
    );
    let mut supervisor = stop_supervisor(&home, &script).with_worker_wait(wait);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (reply, exited_ms)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let pid = boot_pid(&home, 1).expect("spawn 1 recorded its pid");
            let call = in_flight(&ops, &home).await;
            commit(&control, http_stop());
            let reply = call.await.expect("the caller's task finishes");
            let gone = wait_until(wait + DRAIN_BOUND, || !alive(pid)).await;
            (reply, gone.then(wall_ms))
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert_eq!(
        reply,
        Ok(json!({ "aborted": true })),
        "the caller gets the worker's aborted reply"
    );
    let sigterm = sigterm_ms(&home, 1);
    assert!(
        sigterm
            .zip(exited_ms)
            .is_some_and(|(term, gone)| gone.saturating_sub(term) < ms(wait)),
        "the leader exited before the worker deadline: SIGTERM {sigterm:?}, gone {exited_ms:?}"
    );
}

/// A lent sequence that marks `entered` and then holds its reply until `gate` opens: an
/// outcome the exchange has in hand but has not yet delivered.
fn gated_lend(entered: Arc<AtomicBool>, gate: tokio::sync::oneshot::Receiver<()>) -> Request {
    Request::Lend(lend(
        move |_link: &mut WorkerLink, _session: &mut WorkerSession| -> LendFuture<'_> {
            Box::pin(async move {
                entered.store(true, Ordering::SeqCst);
                let _ = gate.await;
                Ok(json!({ "held": true }))
            })
        },
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_reply_reaches_its_caller_after_an_early_reap() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let wait = Duration::from_secs(5);
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let lines = logs();
    let mut supervisor = stop_supervisor(&home, &script).with_worker_wait(wait);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let current = supervisor.exchange_watch();
    let life = Lifetime::new();
    let (exit, (gone, reply)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let pid = boot_pid(&home, 1).expect("spawn 1 recorded its pid");
            let entered = Arc::new(AtomicBool::new(false));
            let (open, gate) = tokio::sync::oneshot::channel();
            let client = current.borrow().clone().expect("generation 1's client");
            let reply = client
                .try_request(gated_lend(Arc::clone(&entered), gate))
                .expect("generation 1 admits the lend");
            let reply = tokio::spawn(reply);
            assert!(
                wait_until(ADMIT_WAIT, || entered.load(Ordering::SeqCst)).await,
                "the lend began before the stop"
            );
            commit(&control, http_stop());
            // The worker exits at SIGTERM, so its reap comes long before the worker deadline.
            // The reaped phase line is logged in the poll that ends the reap, the one that once
            // dropped the drain, so the gate opens only after it.
            let reaped = wait_until(DRAIN_BOUND, || {
                lines.phase_at("stop phase worker_reaped").is_some()
            })
            .await;
            let gone = reaped && !alive(pid);
            let _ = open.send(());
            (gone, reply.await.expect("the caller's task finishes"))
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert!(gone, "the worker exited at SIGTERM");
    assert_eq!(
        reply.map(|delivered| delivered.reply),
        Ok(json!({ "held": true })),
        "the reply held across the reap reaches its caller"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_flight_op_ends_with_channel_at_worker_eof() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let script = held(json!({ "hold_ms": 5000 }), json!("exit"));
    let mut supervisor = stop_supervisor(&home, &script);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, reply) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let call = in_flight(&ops, &home).await;
            commit(&control, http_stop());
            call.await.expect("the caller's task finishes")
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert_eq!(
        reply,
        Err(OpError::Channel),
        "a worker that exits without replying ends the call at EOF"
    );
}

/// The driver's phase instants of one stop against a SIGTERM-ignoring worker.
struct Deadline {
    t0: std::time::Instant,
    closed: Option<std::time::Instant>,
    written: Option<std::time::Instant>,
    terminated: Option<std::time::Instant>,
    reaped: Option<std::time::Instant>,
}

/// Commits a plain stop against a worker that ignores SIGTERM, with a 2 s worker wait.
async fn stop_ignoring_worker(publish: Option<Arc<TestPublish>>) -> Deadline {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    // The drain closes the link early, so the worker must outlive EOF to reach its deadline.
    let script = json!({
        "periodic_groups": [FREE_A, FREE_B],
        "on_sigterm": "ignore",
        "linger_after_eof": true,
    });
    let mut supervisor = stop_supervisor(&home, &script).with_worker_wait(Duration::from_secs(2));
    if let Some(publish) = publish {
        supervisor = supervisor.with_marker_publish(publish);
    }
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, committed) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let committed = commit(&control, http_stop());
            life.wait(DRAIN_BOUND, || false).await;
            committed
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    Deadline {
        t0: committed.t0.into_std(),
        closed: lines.phase_at("stop phase admission_closed"),
        written: lines.phase_at("stop phase marker_written"),
        terminated: lines.phase_at("stop phase worker_terminated"),
        reaped: lines.phase_at("stop phase worker_reaped"),
    }
}

impl Deadline {
    /// From SIGTERM, as the budget counts it, to the worker wait's end. SIGTERM follows the
    /// marker_written line at once, and is counted no later than its cap at t0 + 0.5 s.
    fn worker_wait(&self) -> Option<Duration> {
        let cap = self.t0 + budget::MARKER_IO + budget::SIGNAL_DISPATCH;
        between(
            self.written.map(|written| written.min(cap)),
            self.terminated,
        )
    }
}

/// `later - earlier`, when both were logged in that order.
fn between(
    earlier: Option<std::time::Instant>,
    later: Option<std::time::Instant>,
) -> Option<Duration> {
    later?.checked_duration_since(earlier?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_deadline_is_measured_from_sigterm() {
    // 0.15 s, well inside the 0.4 s bound: a blocking sleep on a loaded macOS host can run
    // 0.2 s long under timer coalescing.
    let publish = TestPublish::new(Write::Sleep(Duration::from_millis(150)));
    let seen = stop_ignoring_worker(Some(publish)).await;
    // The write's deadline runs from the driver's start, which may trail t0 under load.
    let sigterm = between(seen.closed, seen.written);
    let deadline = seen.worker_wait();
    assert!(
        sigterm
            .is_some_and(|after| (Duration::from_millis(150)..=budget::MARKER_IO).contains(&after)),
        "the 0.15 s write moved SIGTERM by 0.15 s: {sigterm:?} (driver started at t0 + {:?})",
        between(Some(seen.t0), seen.closed),
    );
    assert!(
        deadline.is_some_and(
            |wait| (Duration::from_secs(2)..=Duration::from_millis(2250)).contains(&wait)
        ),
        "the worker deadline is SIGTERM plus the worker wait: {deadline:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn term_ignoring_worker_killed_at_worker_deadline() {
    let seen = stop_ignoring_worker(None).await;
    let deadline = seen.worker_wait();
    let reap = between(seen.terminated, seen.reaped);
    assert!(
        deadline.is_some_and(
            |wait| (Duration::from_secs(2)..=Duration::from_millis(2250)).contains(&wait)
        ),
        "W3 starts at SIGTERM plus the worker wait: {deadline:?} (written at t0 + {:?})",
        between(Some(seen.t0), seen.written),
    );
    assert!(
        reap.is_some_and(|reap| reap <= budget::KILL_REAP),
        "W3 ends within 0.5 s of its start: {reap:?}"
    );
}

/// Whether spawn 1's two descendants were alive once the stop ended, as (same group, own
/// session).
async fn descendants_after(request: StopRequest) -> (bool, bool, bool) {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let script = json!({ "periodic_groups": [FREE_A, FREE_B], "descendants": true });
    let restart = request.intent == StopIntent::Restart;
    let mut supervisor = stop_supervisor(&home, &script);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, respawned) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            commit(&control, request);
            if restart {
                respawned(&life, &ops, &home).await
            } else {
                life.wait(DRAIN_BOUND, || false).await
            }
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    let (own_group, own_session) = descendants(&home, 1).expect("spawn 1 started its descendants");
    let group_gone = wait_until(ADMIT_WAIT, || !alive(own_group)).await;
    let session_alive = alive(own_session);
    for spawn in [1, 2] {
        if let Some((group, session)) = descendants(&home, spawn) {
            end_process(group);
            end_process(session);
        }
    }
    (respawned, !group_gone, session_alive)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_exit_before_deadline_still_sweeps_group() {
    let (_, group_alive, _) = descendants_after(http_stop()).await;
    assert!(
        !group_alive,
        "the group sweep killed the TERM-ignoring same-group descendant after the leader exited"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn separate_group_terminal_process_survives_ordinary_restart() {
    let (respawned, group_alive, session_alive) = descendants_after(http_restart(false)).await;
    assert!(respawned, "the restart respawned the worker");
    assert!(
        session_alive,
        "the own-session terminal process survived the restart"
    );
    assert!(!group_alive, "the same-group descendant was killed");
}
