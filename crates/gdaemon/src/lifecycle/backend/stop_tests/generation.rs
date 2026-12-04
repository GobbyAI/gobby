//! The generation a stop ends: a restart's W5 finishes it, its predecessor stays fenced, a stale
//! Retire is ignored, Ready after `begin` writes no frame, an unhanded release serves again,
//! and the backoff and no-child arms take a committed stop.

use super::*;

fn free_script() -> Value {
    json!({ "periodic_groups": [FREE_A, FREE_B] })
}

/// One sandbox call through the published op client.
async fn call(ops: &WorkerOps) -> Result<Value, OpError> {
    ops.invoke(SANDBOX, json!({}), Instant::now() + OP_DEADLINE)
        .await
}

/// Lets spawn 1's parked create finish.
fn release_create(home: &Path) {
    std::fs::write(home.join("create-release"), b"").expect("the release file is written");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_w5_finishes_the_generation() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let mut supervisor = stop_supervisor(home, &free_script());
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (respawned, in_progress, exit_intent, reply)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            commit(&control, http_restart(false));
            let respawned = respawned(&life, &ops, home).await;
            let exit_intent = control.exit_intent().borrow().is_some();
            (
                respawned,
                control.in_progress(),
                exit_intent,
                call(&ops).await,
            )
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert!(
        respawned,
        "W5 respawned the worker and generation 2 attached"
    );
    assert!(!in_progress, "the finished restart reopened admission");
    assert!(!exit_intent, "exit_intent reads None after the restart");
    assert_eq!(reply, Ok(json!(0)), "generation 2 serves a call");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_predecessor_stays_fenced_through_w5() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let mut supervisor = stop_supervisor(home, &free_script());
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (respawned, old_reply)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            let old = ops.current().expect("generation 1's client is published");
            commit(&control, http_restart(false));
            let respawned = respawned(&life, &ops, home).await;
            let old_reply = old
                .invoke(SANDBOX, json!({}), Instant::now() + OP_DEADLINE)
                .await;
            (respawned, old_reply)
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert!(
        respawned,
        "W5 respawned the worker and generation 2 attached"
    );
    assert_eq!(
        old_reply,
        Err(OpError::Channel),
        "generation 1's client refuses after the respawn"
    );
    assert_eq!(frames(home, 1, SANDBOX), 0, "no frame reached spawn 1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_generations_retire_is_ignored_after_respawn() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let mut supervisor = stop_supervisor(home, &free_script());
    let control = supervisor.stop_control();
    let retire = supervisor.retire_sender();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (respawned, booted, serving)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            commit(&control, http_restart(false));
            let respawned = respawned(&life, &ops, home).await;
            let _ = retire.send(Retire { generation: 1 });
            let booted = wait_until(QUIET, || booted_after(home, 2)).await;
            let serving = ops.current().map(|client| client.generation());
            (respawned, booted, serving)
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert!(
        respawned,
        "W5 respawned the worker and generation 2 attached"
    );
    assert!(
        !booted,
        "the stopped generation's Retire spawned no third worker"
    );
    assert_eq!(serving, Some(2), "generation 2's client stays current");
}

/// Observations of a start aborted inside a reservation, then replaced after release.
struct Window {
    attached: bool,
    held_reply: Result<Value, OpError>,
    frames_after_begin: usize,
    successor: Option<u64>,
    backoff: bool,
    predecessor_drained: bool,
    released_reply: Result<Value, OpError>,
    released_periodic: bool,
}

fn startup_frames(home: &Path) -> usize {
    records(home)
        .iter()
        .filter(|entry| entry["spawn"] == 1 && entry["kind"] == "worker_frame")
        .count()
}

async fn ready_in_the_window(home: &Path) -> Window {
    let script =
        json!({ "periodic_groups": [FREE_A, FREE_B], "park_create": true, "record_frames": true });
    let mut supervisor = stop_supervisor(home, &script);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let mut state = supervisor.subscribe();
    let lines = logs();
    let life = Lifetime::new();
    let (_exit, window) = life
        .run(&mut supervisor, async {
            assert!(
                life.wait(SPAWN_WAIT, || home.join("create-parked").exists())
                    .await,
                "spawn 1's create parked"
            );
            let reservation = control.begin(Instant::now()).expect("reserve the stop");
            let before = startup_frames(home);
            assert!(before > 0, "the fixture recorded the admitted create frame");
            release_create(home);
            // Wait for the fenced attempt to end, or detect a regression that attaches it.
            assert!(
                life.wait(SPAWN_WAIT, || {
                    lines
                        .phase_at("worker start aborted by the generation fence")
                        .is_some()
                        || ops.current().is_some()
                })
                .await,
                "the parked create reply completed"
            );
            let attached = ops.current().is_some();
            let held_reply = call(&ops).await;
            let frames_after_begin = startup_frames(home) - before;
            drop(reservation);
            let backoff = tokio::select! {
                biased;
                _ = state.wait_for(|state| matches!(state, BackendStatus::Backoff { .. })) => true,
                _ = life.wait(SPAWN_WAIT, || ops.current().is_some()) => false,
            };
            let successor = ops.current().map(|client| client.generation());
            let predecessor_drained = sigterm_ms(home, 1).is_some()
                && lines.phase_at("stop phase worker_reaped").is_some();
            let released_reply = call(&ops).await;
            let released_periodic = match successor {
                Some(generation) => {
                    wait_until(ADMIT_WAIT, || !periodic_calls(home, generation).is_empty()).await
                }
                None => false,
            };
            Window {
                attached,
                held_reply,
                frames_after_begin,
                successor,
                backoff,
                predecessor_drained,
                released_reply,
                released_periodic,
            }
        })
        .await;
    window
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ready_after_begin_writes_no_frame() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let window = ready_in_the_window(tempdir.path()).await;
    assert_eq!(
        window.frames_after_begin, 0,
        "only the admitted create frame reached the worker"
    );
    assert!(!window.attached, "the fenced worker did not reach Ready");
    assert_eq!(window.held_reply, Err(OpError::NotServing));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generation_spawned_in_the_window_is_replaced_and_serves_after_release() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let window = ready_in_the_window(tempdir.path()).await;
    assert!(
        !window.backoff,
        "aborting against a reservation does not count as a crash"
    );
    assert_eq!(
        window.successor,
        Some(2),
        "release starts a fresh generation"
    );
    assert!(window.predecessor_drained, "the predecessor was drained");
    assert_eq!(
        window.released_reply,
        Ok(json!(0)),
        "the successor serves invokes"
    );
    assert!(
        window.released_periodic,
        "the successor serves periodic frames"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unhanded_release_restores_the_live_generation() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let mut supervisor = stop_supervisor(home, &free_script());
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (held_reply, released_reply, serving, termed)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            let reservation = control
                .begin(Instant::now())
                .expect("an idle supervisor's control reserves the stop");
            let held_reply = call(&ops).await;
            drop(reservation);
            let released_reply = call(&ops).await;
            (
                held_reply,
                released_reply,
                ops.current().map(|client| client.generation()),
                sigterm_of(home, 1).is_some(),
            )
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert_eq!(
        held_reply,
        Err(OpError::Channel),
        "the reservation fenced the live generation"
    );
    assert_eq!(
        released_reply,
        Ok(json!(0)),
        "the unhanded release let the same generation serve again"
    );
    assert_eq!(serving, Some(1), "generation 1 stays current");
    assert_eq!(
        frames(home, 1, SANDBOX),
        1,
        "only the call after the release reached the worker"
    );
    assert!(!termed, "the unhanded reservation sent no SIGTERM");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_request_queued_before_begin_writes_no_frame_during_held_w1() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    // The first group's start is held 2 s, so the second waits behind it; the worker keeps
    // serving through SIGTERM until its deadline.
    let mut script = json!({ "periodic_groups": [FREE_A, FREE_B], "on_sigterm": "ignore" });
    script[START] = json!({ "hold_ms": 2000 });
    let publish = TestPublish::new(Write::GateFirst);
    let mut supervisor = stop_supervisor(home, &script)
        .with_marker_publish(publish.clone())
        .with_worker_wait(Duration::from_secs(3));
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, starts) = life
        .run(&mut supervisor, async {
            assert!(
                life.wait(SPAWN_WAIT, || frames(home, 1, START) == 1).await,
                "the first group's start is in flight"
            );
            assert!(ops.current().is_some(), "generation 1 attached");
            commit(&control, http_stop());
            // Past the held reply, when an unfenced queue would write the second start.
            life.wait(Duration::from_secs(4), || {
                record_ms(home, "reply", START).is_some()
            })
            .await;
            // A window that ends early once a second start lands.
            wait_until(Duration::from_millis(500), || frames(home, 1, START) > 1).await;
            let starts = frames(home, 1, START);
            publish.release();
            starts
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert_eq!(
        starts, 1,
        "only the start in flight at begin reached the worker"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_backoff_ends_without_a_second_spawn() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let mut supervisor = stop_supervisor(home, &crash_script());
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, (crashed, ended_itself)) = life
        .run(&mut supervisor, async {
            let crashed = ready_ran(home, 1).await && backoff_entered(&mut status).await;
            commit(&control, http_stop());
            life.wait(DRAIN_BOUND, || false).await;
            (crashed, life.exited())
        })
        .await;
    assert!(crashed, "spawn 1 crashed after its order");
    assert!(
        ended_itself,
        "the committed stop ended the lifetime before any signal"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "the stop committed in the backoff stops: {exit:?}"
    );
    assert!(!booted_after(home, 1), "no second worker was spawned");
}

/// A writer inside its renames when its stop's close runs, finishing `after` it: a publication
/// that ran past its deadline on a merely slow file system.
struct FinishesAfterClose {
    after: Duration,
    finished: AtomicBool,
}

impl MarkerPublish for FinishesAfterClose {
    fn publish(
        &self,
        _home: &Path,
        slot: &MarkerSlot,
        stop_id: u64,
        _source: &str,
        _intent: MarkerIntent,
        _details: Option<Map<String, Value>>,
    ) -> std::io::Result<Published> {
        let _held = slot.hold_publishing(stop_id);
        // Spins rather than sleeps: on a loaded host a timed sleep overshoots by far more than
        // the close allowance, and the writer must end a set time after the close.
        let spin_until = |done: &dyn Fn() -> bool, bound: std::time::Instant| {
            while !done() && std::time::Instant::now() < bound {
                std::thread::yield_now();
            }
        };
        let start = std::time::Instant::now();
        spin_until(&|| slot.revoked(stop_id), start + Duration::from_secs(10));
        let revoked_at = std::time::Instant::now();
        spin_until(&|| false, revoked_at + self.after);
        self.finished.store(true, Ordering::SeqCst);
        Ok(Published::Renamed)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_in_backoff_respawns_when_the_rename_ends_inside_the_close_allowance() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let script = json!({
        "periodic_groups": [FREE_A, FREE_B],
        "by_spawn": { "1": { "exit_after": READY, "exit_status": 1, "exit_delay_ms": 200 } },
    });
    let publish = Arc::new(FinishesAfterClose {
        after: Duration::from_millis(10),
        finished: AtomicBool::new(false),
    });
    let mut supervisor = stop_supervisor(home, &script).with_marker_publish(publish.clone());
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, (crashed, phases, respawned)) = life
        .run(&mut supervisor, async {
            let crashed = ready_ran(home, 1).await && backoff_entered(&mut status).await;
            let committed = std::time::Instant::now();
            commit(&control, http_restart(false));
            let respawned = respawned(&life, &ops, home).await;
            // The worker path logs its phases; the backoff's childless stop logs none. Spawn 1's
            // crash may log its own reap before the commit, and the lifetime's end logs a stop
            // of spawn 2 after this, so only the phases between them count.
            (crashed, lines.phases_since(committed), respawned)
        })
        .await;
    assert!(
        crashed,
        "spawn 1 crashed after its order and the supervisor backed off"
    );
    assert!(
        phases.is_empty(),
        "the restart was taken in the backoff, with no worker: {phases:?}"
    );
    assert!(
        wait_until(ADMIT_WAIT, || publish.finished.load(Ordering::SeqCst)).await,
        "the writer was inside its renames at the close and finished after it"
    );
    assert!(
        respawned,
        "the restart respawned: a rename ending inside the close allowance is not pending: \
         {exit:?}; warnings {:?}",
        lines.daemon(tracing::Level::WARN)
    );
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hold_without_child_ends_on_a_committed_stop() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let mut supervisor = stop_supervisor(home, &free_script()).without_child();
    let control = supervisor.stop_control();
    let life = Lifetime::new();
    let (exit, ended_itself) = life
        .run(&mut supervisor, async {
            commit(&control, http_stop());
            life.wait(Duration::from_secs(5), || false).await;
            life.exited()
        })
        .await;
    assert!(
        ended_itself,
        "the committed stop ended the childless lifetime within 5 s"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "the childless supervisor stops: {exit:?}"
    );
    assert!(boots(home).is_empty(), "no worker was spawned");
}
