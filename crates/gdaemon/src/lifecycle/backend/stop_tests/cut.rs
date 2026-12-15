//! The periodic cut a stop makes at W0 (J7, J9 (1), J12) and T1's fallback (J9 (2), J10): the
//! stop driver fences the lease's periodic work before W1, cuts it at
//! `min(W0 + NATIVE_STOP_BOUND + 250 ms, reap_end(sigterm_cap) - 250 ms)` (J13d), and the
//! lifetime's end awaits that cut until 250 ms past it, then goes on without it.
//!
//! The lease's native group runs one synthetic step whose behavior each test picks. The two
//! detach tests hold a real lease on the test hub, so T2's release is observable (J13c).

use super::*;
use crate::lease::{ActiveDaemonLease, NamedLock};
use crate::periodic::driver::NATIVE_STOP_BOUND;

/// R4's line when the cut fires with periodic tasks still running.
const OUTLIVED: &str = "periodic tasks outlived their stop bound; aborting them";
/// The lifetime end's line when the aborted tasks are still joining at T1's bound.
const T1_LINE: &str = "periodic tasks did not finish aborting inside T1; exiting without them";
/// The injected worker wait, so the cut comes at t0 + 2.75 s.
const WORKER_WAIT: Duration = Duration::from_secs(2);
/// J13d's margin, and T1's bound past the cut.
const MARGIN: Duration = Duration::from_millis(250);
/// Scheduling slack on a loaded host.
const TOLERANCE: Duration = Duration::from_millis(500);

/// The cut for a stop committed at `t0` under the injected worker wait.
fn cut_at(t0: Instant) -> Instant {
    let mut budget = budget::StopBudget::starting(t0);
    budget.worker_wait = WORKER_WAIT;
    (t0 + NATIVE_STOP_BOUND + MARGIN).min(budget.reap_end(budget.sigterm_cap) - MARGIN)
}

/// A std gate a native step blocks its thread on.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    opened: Condvar,
    entered: AtomicBool,
}

impl Gate {
    fn block(&self) {
        self.entered.store(true, Ordering::SeqCst);
        let mut open = lock(&self.open);
        while !*open {
            open = self
                .opened
                .wait(open)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn open(&self) {
        *lock(&self.open) = true;
        self.opened.notify_all();
    }

    fn is_open(&self) -> bool {
        *lock(&self.open)
    }

    fn entered(&self) -> bool {
        self.entered.load(Ordering::SeqCst)
    }
}

/// What the native step does once it runs.
#[derive(Clone, Copy)]
enum Hold {
    /// Finishes at once.
    Done,
    /// Finishes `linger` after its stop signal.
    Linger(Duration),
    /// Ignores its stop signal, so only an abort ends it.
    Ignore,
    /// At its stop signal, blocks its thread inside its poll until the gate opens.
    BlockPoll,
    /// Ignores its stop signal, and its drop blocks on the gate.
    BlockDrop,
}

/// The step's state, shared by every run.
struct Probe {
    hold: Hold,
    runs: AtomicUsize,
    stopped_at: Mutex<Option<std::time::Instant>>,
    finished: AtomicBool,
    ended: AtomicBool,
    gate: Gate,
}

impl Probe {
    fn new(hold: Hold) -> Arc<Self> {
        Arc::new(Self {
            hold,
            runs: AtomicUsize::new(0),
            stopped_at: Mutex::new(None),
            finished: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            gate: Gate::default(),
        })
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    fn stopped_at(&self) -> Option<std::time::Instant> {
        *lock(&self.stopped_at)
    }

    /// Whether a run finished on its own.
    fn finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    /// Whether a run's future was dropped, finished or aborted.
    fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    fn note_stopped(&self) {
        lock(&self.stopped_at).get_or_insert_with(std::time::Instant::now);
    }
}

/// Marks the run ended when its future drops.
struct Ended(Arc<Probe>);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.ended.store(true, Ordering::SeqCst);
    }
}

/// Blocks the dropping thread on the gate.
struct BlockingDrop(Arc<Probe>);

impl Drop for BlockingDrop {
    fn drop(&mut self) {
        self.0.gate.block();
    }
}

struct CutNative(Arc<Probe>);

impl NativeStep for CutNative {
    fn run(&self, mut stop: NativeStop) -> NativeFuture {
        let probe = Arc::clone(&self.0);
        probe.runs.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let _ended = Ended(Arc::clone(&probe));
            match probe.hold {
                Hold::Done => {}
                Hold::Linger(linger) => {
                    stop.stopped().await;
                    probe.note_stopped();
                    tokio::time::sleep(linger).await;
                }
                Hold::Ignore => {
                    stop.stopped().await;
                    probe.note_stopped();
                    std::future::pending::<()>().await;
                }
                Hold::BlockPoll => {
                    stop.stopped().await;
                    probe.note_stopped();
                    probe.gate.block();
                }
                Hold::BlockDrop => {
                    let _blocking = BlockingDrop(Arc::clone(&probe));
                    stop.stopped().await;
                    probe.note_stopped();
                    std::future::pending::<()>().await;
                }
            }
            probe.finished.store(true, Ordering::SeqCst);
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

/// Opens the probe's gate when the test ends, however it ends.
struct OpenOnDrop(Arc<Probe>);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.gate.open();
    }
}

/// The fixture script for a worker that runs to its stop.
fn free_script() -> Value {
    json!({ "periodic_groups": [FREE_A, FREE_B] })
}

/// A Rust-mode supervisor over the stop fixture worker, run by `script`, whose lease runs
/// `probe`'s native step, with the injected worker wait.
fn cut_supervisor(
    home: &Path,
    probe: &Arc<Probe>,
    lease: Option<Arc<NamedLock<ActiveDaemonLease>>>,
    script: &Value,
) -> BackendSupervisor {
    let probe = Arc::clone(probe);
    let build = move || {
        let registry = Arc::new(Registry::new(free_groups()));
        registry
            .bind_native(NATIVE_STEP, Arc::new(CutNative(Arc::clone(&probe))))
            .expect("the native step binds before the lease's driver starts");
        registry
    };
    BackendSupervisor::with_runner(
        lease,
        claim(home),
        stop_config(home, script),
        RunnerMode::Rust,
    )
    .with_recovery(recovery_driver(Vec::new()))
    .with_periodic(build, HUB)
    .with_worker_wait(WORKER_WAIT)
}

/// The warn lines, at any target, that start with `prefix`, with when each was logged.
fn warned_at(lines: &Lines, prefix: &str) -> Vec<std::time::Instant> {
    lock(&lines.0)
        .iter()
        .filter(|line| line.level == tracing::Level::WARN && line.message.starts_with(prefix))
        .map(|line| line.at)
        .collect()
}

/// The std instant `at` stands for.
fn std_at(at: Instant) -> std::time::Instant {
    at.into_std()
}

/// One stop against a running native step: what the test saw, and when.
struct CutRun {
    exit: anyhow::Result<SupervisorExit>,
    t0: Instant,
    ended: bool,
    ended_at: std::time::Instant,
}

/// Starts the lifetime, waits for the native step's run, commits `request` and waits up to
/// `ceiling` for the lifetime to end.
async fn stop_with_native(
    home: &Path,
    probe: &Arc<Probe>,
    request: StopRequest,
    ceiling: Duration,
) -> CutRun {
    let mut supervisor = cut_supervisor(home, probe, None, &free_script());
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (t0, ended, ended_at)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            assert!(
                wait_until(ADMIT_WAIT, || probe.runs() == 1).await,
                "the native step runs at the lease's start"
            );
            let t0 = commit(&control, request).t0;
            let ended = wait_until(ceiling, || life.exited()).await;
            (t0, ended, std::time::Instant::now())
        })
        .await;
    CutRun {
        exit,
        t0,
        ended,
        ended_at,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_reap_waits_for_a_running_native_up_to_its_step_bound() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = Probe::new(Hold::Linger(Duration::from_secs(1)));
    let run = stop_with_native(tempdir.path(), &probe, signal_request(), SPAWN_WAIT).await;
    assert!(run.ended, "the lifetime ended");
    assert_eq!(
        run.exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "{:?}",
        run.exit
    );
    assert!(
        probe.finished(),
        "the native step finished on its own before the lifetime ended"
    );
    assert!(
        run.ended_at <= std_at(cut_at(run.t0) + MARGIN + TOLERANCE),
        "the lifetime ended by the cut's T1 bound"
    );
    assert!(
        warned_at(&lines, OUTLIVED).is_empty() && warned_at(&lines, T1_LINE).is_empty(),
        "a step that finishes inside its bound is neither cut nor left behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_reap_with_no_native_running_keeps_t1_at_a_quarter_second() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = Probe::new(Hold::Done);
    let run = stop_with_native(tempdir.path(), &probe, signal_request(), SPAWN_WAIT).await;
    assert!(run.ended, "the lifetime ended");
    assert_eq!(
        run.exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "{:?}",
        run.exit
    );
    let reaped = lines
        .phase_at("stop phase worker_reaped")
        .expect("the worker was reaped");
    assert!(
        run.ended_at <= reaped + MARGIN + TOLERANCE,
        "with no native running the lifetime ends 250 ms after the reap: took {:?}",
        run.ended_at.saturating_duration_since(reaped)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_native_is_cut_at_the_w0_deadline_with_todays_record() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = Probe::new(Hold::Ignore);
    let run = stop_with_native(tempdir.path(), &probe, signal_request(), SPAWN_WAIT).await;
    let cut = std_at(cut_at(run.t0));
    let outlived = warned_at(&lines, OUTLIVED);
    assert!(
        outlived.len() == 1 && outlived[0] >= cut && outlived[0] <= cut + TOLERANCE,
        "R4's warn line is logged once, at the W0 cut: {:?} against the cut",
        outlived
            .iter()
            .map(|at| at.saturating_duration_since(cut))
            .collect::<Vec<_>>()
    );
    assert!(
        probe.ended() && !probe.finished(),
        "the step that ignored its stop was aborted"
    );
    assert!(run.ended, "the lifetime ended");
    assert!(
        run.ended_at <= cut + MARGIN + TOLERANCE,
        "the lifetime ended by the cut's T1 bound"
    );
    assert!(
        warned_at(&lines, T1_LINE).is_empty(),
        "an aborted step that joined at once is not left behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_drain_by_is_called_at_w0_before_the_marker_write() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = Probe::new(Hold::Linger(Duration::ZERO));
    let run = stop_with_native(tempdir.path(), &probe, http_stop(), SPAWN_WAIT).await;
    assert!(run.ended, "the lifetime ended: {:?}", run.exit);
    let written = lines.phase_at("stop phase marker_written").expect("W1 ran");
    let stopped = probe.stopped_at();
    assert!(
        stopped.is_some_and(|stopped| stopped <= written),
        "the native step was told to stop before W1 ended"
    );
    assert_eq!(probe.runs(), 1, "no native run started after W0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_detaches_only_the_generation_and_the_handle_serves_the_respawn() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let probe = Probe::new(Hold::Linger(Duration::ZERO));
    let mut supervisor = cut_supervisor(home, &probe, None, &free_script());
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (respawned, stopped_at_respawn)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            assert!(
                wait_until(ADMIT_WAIT, || probe.runs() == 1).await,
                "the native step runs at the lease's start"
            );
            commit(&control, http_restart(false));
            let respawned = respawned(&life, &ops, home).await
                && wait_until(ADMIT_WAIT, || {
                    ops.current().is_some_and(|client| client.generation() == 2)
                })
                .await;
            (respawned, probe.stopped_at())
        })
        .await;
    assert!(respawned, "the restart respawned generation 2");
    assert_eq!(
        stopped_at_respawn, None,
        "the restart left the lease's periodic work running"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "{exit:?}"
    );
    assert!(
        probe.stopped_at().is_some(),
        "the lifetime's own end drained the same periodic work"
    );
}

/// A drain that drops the step inline blocks the case's thread with it, so only another
/// thread can open the gate, well past `ceiling`; the case then fails, not hangs.
fn open_late(probe: &Arc<Probe>, ceiling: Instant) {
    let watchdog = Arc::clone(probe);
    let wake = std_at(ceiling) + Duration::from_secs(10);
    std::thread::spawn(move || {
        std::thread::sleep(wake.saturating_duration_since(std::time::Instant::now()));
        watchdog.gate.open();
    });
}

/// J9/J10 hold on the worker-less path too: a Stop committed in the crash backoff fences and
/// cuts the lease's periodic work at W0, and T1 goes on without a native whose drop blocks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_in_the_crash_backoff_cuts_and_detaches_a_held_native() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let probe = Probe::new(Hold::BlockDrop);
    // Armed before the step can run, so a panic opens the gate as it unwinds.
    let _release = OpenOnDrop(Arc::clone(&probe));
    let mut supervisor = cut_supervisor(home, &probe, None, &crash_script());
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, (crashed, t0, ended, ended_at)) = life
        .run(&mut supervisor, async {
            assert!(
                wait_until(ADMIT_WAIT, || probe.runs() == 1).await,
                "the native step runs at the lease's start"
            );
            let crashed = ready_ran(home, 1).await && backoff_entered(&mut status).await;
            let t0 = commit(&control, http_stop()).t0;
            let ceiling = cut_at(t0) + MARGIN + Duration::from_secs(5);
            open_late(&probe, ceiling);
            let ended = wait_until(ceiling - Instant::now(), || life.exited()).await;
            let ended_at = std::time::Instant::now();
            probe.gate.open();
            (crashed, t0, ended, ended_at)
        })
        .await;
    assert!(crashed, "spawn 1 crashed into the backoff");
    let cut = std_at(cut_at(t0));
    assert!(probe.gate.entered(), "the step's drop blocked on its gate");
    let t1 = warned_at(&lines, T1_LINE);
    assert!(
        t1.len() == 1 && t1[0] >= cut + MARGIN && t1[0] <= cut + MARGIN + TOLERANCE,
        "the T1 line is logged once, 250 ms past the cut: {:?} against the cut",
        t1.iter()
            .map(|at| at.saturating_duration_since(cut))
            .collect::<Vec<_>>()
    );
    assert!(ended, "the lifetime ended: {exit:?}");
    assert!(
        ended_at <= cut + MARGIN + TOLERANCE,
        "the lifetime ended by the cut's T1 bound: took {:?} past the cut",
        ended_at.saturating_duration_since(cut)
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "{exit:?}"
    );
    assert!(!booted_after(home, 1), "no second worker was spawned");
}

/// A Restart that reopened admission leaves no budget behind: a later exit with no stop
/// committed drains the periodic work as before, and cuts nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_that_reopened_admission_leaves_no_cut_for_a_later_exit() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let probe = Probe::new(Hold::Linger(Duration::from_secs(1)));
    let crash = json!({ "exit_after": READY, "exit_status": 1, "exit_delay_ms": 200 });
    let script = json!({
        "periodic_groups": [FREE_A, FREE_B],
        "by_spawn": { "1": crash.clone(), "2": crash },
    });
    let mut supervisor = cut_supervisor(home, &probe, None, &script);
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, (first, second)) = life
        .run(&mut supervisor, async {
            let first = ready_ran(home, 1).await && backoff_entered(&mut status).await;
            commit(&control, http_restart(false));
            let second = ready_ran(home, 2).await && backoff_entered(&mut status).await;
            // The shutdown that follows commits no stop.
            (first, second)
        })
        .await;
    assert!(first, "spawn 1 crashed into the backoff");
    assert!(
        second,
        "the restart reopened admission, and spawn 2 crashed into its own backoff"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "{exit:?}"
    );
    assert!(
        warned_at(&lines, OUTLIVED).is_empty() && probe.finished(),
        "nothing cut the periodic work: the native finished on its own"
    );
}

/// J13c: the lease is held on the hub, so T2's release shows as a standby acquiring it.
mod detach {
    use super::*;
    use crate::startup::gate::tests::hub::hub_case;

    /// What the test saw around T1 and T2, with the native step held on its gate throughout.
    struct Detached {
        exit: anyhow::Result<SupervisorExit>,
        t0: Instant,
        released_while_held: bool,
        ended: bool,
        ended_at: std::time::Instant,
        runs: usize,
        /// The T1 join end the stop's cut chose.
        join_end: Option<Instant>,
    }

    /// How a held case reaches its stop.
    struct Setup {
        script: Value,
        request: StopRequest,
        /// A marker writer the case releases when it ends.
        publish: Option<Arc<TestPublish>>,
        /// Commits in spawn 1's crash backoff, not against the attached worker.
        in_backoff: bool,
        /// How long past the cut's T1 bound the case waits for T2's release.
        allowance: Duration,
        /// Runs no worker: the lifetime only holds the lease and its periodic work.
        childless: bool,
        /// W2's SIGTERM fails with this errno.
        sigterm_errno: Option<i32>,
    }

    /// Releases the case's marker writer when the case ends, however it ends.
    struct ReleaseOnDrop(Option<Arc<TestPublish>>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(publish) = &self.0 {
                publish.release();
            }
        }
    }

    async fn detach_case(hold: Hold) -> anyhow::Result<()> {
        let setup = Setup {
            script: free_script(),
            request: signal_request(),
            publish: None,
            in_backoff: false,
            allowance: Duration::from_secs(5),
            childless: false,
            sigterm_errno: None,
        };
        held_case(hold, setup, assert_detached).await
    }

    /// Runs `setup`'s stop against a held lease with `hold`'s native running, then `check`s
    /// what the case saw.
    async fn held_case(
        hold: Hold,
        setup: Setup,
        check: fn(&Lines, &Probe, &Detached),
    ) -> anyhow::Result<()> {
        hub_case(async move |hub| {
            let lines = logs();
            let mut lease = hub.lease()?;
            anyhow::ensure!(lease.try_acquire().await?, "the case acquires the lease");
            let lease = Arc::new(NamedLock::new(lease));
            let tempdir = tempfile::tempdir()?;
            let home = tempdir.path();
            let probe = Probe::new(hold);
            // Armed before the step can run, so a panic anywhere in the case opens the gate as
            // it unwinds and no held step outlives the case's runtime.
            let _release = OpenOnDrop(Arc::clone(&probe));
            let _writer = ReleaseOnDrop(setup.publish.clone());
            let mut supervisor = cut_supervisor(home, &probe, Some(lease), &setup.script);
            if let Some(publish) = &setup.publish {
                supervisor = supervisor.with_marker_publish(Arc::clone(publish) as _);
            }
            if setup.childless {
                supervisor = supervisor.without_child();
            }
            if let Some(errno) = setup.sigterm_errno {
                supervisor = supervisor.with_failing_sigterm(errno);
            }
            let control = supervisor.stop_control();
            let ops = supervisor.worker_ops();
            let mut status = supervisor.subscribe();
            let mut standby = hub.lease()?;
            let life = Lifetime::new();
            let (exit, observed) = life
                .run(&mut supervisor, async {
                    if setup.in_backoff {
                        assert!(
                            ready_ran(home, 1).await && backoff_entered(&mut status).await,
                            "spawn 1 crashed into the backoff"
                        );
                    } else if !setup.childless {
                        assert!(attached(&ops, home).await, "generation 1 attached");
                    }
                    assert!(
                        wait_until(ADMIT_WAIT, || probe.runs() == 1).await,
                        "the native step runs at the lease's start"
                    );
                    let t0 = commit(&control, setup.request).t0;
                    let ceiling = cut_at(t0) + MARGIN + setup.allowance;
                    open_late(&probe, ceiling);
                    // A lease attempt connects afresh, and one poll of that connect holds its
                    // thread for tens of milliseconds. One blocked worker can keep a runtime's
                    // timers from firing however many workers it has, so the attempts run on a
                    // thread and a runtime of their own, where they cannot delay the supervisor's
                    // T1 timer.
                    let held = Arc::clone(&probe);
                    let observer = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("the observer's runtime");
                    let released_while_held = tokio::task::spawn_blocking(move || {
                        observer.block_on(async {
                            let mut released = false;
                            while !released && Instant::now() < ceiling {
                                released = standby.try_acquire().await.unwrap_or(false);
                                if !released {
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                            }
                            released && !held.gate.is_open()
                        })
                    })
                    .await
                    .expect("the standby lease observer runs to its end");
                    let ended = wait_until(Duration::from_secs(5), || life.exited()).await;
                    // The lifetime's own end, so the observer's last lease attempt, which
                    // connects afresh, does not move it.
                    let ended_at = life.exited_at().unwrap_or_else(std::time::Instant::now);
                    let runs = probe.runs();
                    // Only now does the held step go on.
                    probe.gate.open();
                    (t0, released_while_held, ended, ended_at, runs)
                })
                .await;
            let (t0, released_while_held, ended, ended_at, runs) = observed;
            let seen = Detached {
                exit,
                t0,
                released_while_held,
                ended,
                ended_at,
                runs,
                join_end: supervisor.cut_join_end(),
            };
            check(&lines, &probe, &seen);
            Ok(())
        })
        .await
    }

    fn assert_detached(lines: &Lines, probe: &Probe, seen: &Detached) {
        assert_cut_detached(lines, probe, seen);
        assert_eq!(
            seen.exit.as_ref().ok(),
            Some(&SupervisorExit::Stopped),
            "{:?}",
            seen.exit
        );
    }

    /// The cut's record, T1's detach and T2's release while the step is held, whatever the
    /// lifetime's exit.
    fn assert_cut_detached(lines: &Lines, probe: &Probe, seen: &Detached) {
        let cut = std_at(cut_at(seen.t0));
        assert!(probe.gate.entered(), "the step blocked on its gate");
        let outlived = warned_at(lines, OUTLIVED);
        assert!(
            outlived.len() == 1 && outlived[0] >= cut && outlived[0] <= cut + TOLERANCE,
            "R4's warn line is logged once, at the W0 cut"
        );
        let t1 = warned_at(lines, T1_LINE);
        assert!(
            t1.len() == 1 && t1[0] >= cut + MARGIN && t1[0] <= cut + MARGIN + TOLERANCE,
            "the T1 line is logged once, 250 ms past the cut: {:?} against the cut",
            t1.iter()
                .map(|at| at.saturating_duration_since(cut))
                .collect::<Vec<_>>()
        );
        assert!(
            seen.released_while_held,
            "T2 released the lease while the step was still held on its gate"
        );
        assert_eq!(seen.runs, 1, "no step was admitted after W0");
        assert!(seen.ended, "the lifetime ended: {:?}", seen.exit);
        assert!(
            seen.ended_at <= cut + MARGIN + TOLERANCE,
            "the lifetime ended by the cut's T1 bound: took {:?} past the cut",
            seen.ended_at.saturating_duration_since(cut)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_blocked_inside_its_poll_is_detached_after_deadline_plus_250ms()
    -> anyhow::Result<()> {
        // test-quality: allow NO_ASSERTION -- detach_case runs assert_detached on the cut, the release and the exit
        detach_case(Hold::BlockPoll).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_whose_cancellation_cleanup_blocks_is_detached() -> anyhow::Result<()> {
        // test-quality: allow NO_ASSERTION -- detach_case runs assert_detached on the cut, the release and the exit
        detach_case(Hold::BlockDrop).await
    }

    /// The warn line each path logs when a pending marker turns a Restart into Stopped.
    const PENDING_LINES: [&str; 2] = [
        "stop marker still pending; not respawning",
        "stop marker pending: file system stalled",
    ];

    /// A committed Restart whose marker writer stalls inside its renames: the stop ends the
    /// lifetime, so it cuts the lease's periodic work then, under the same budget's bound.
    fn stalled_restart(in_backoff: bool) -> Setup {
        Setup {
            script: if in_backoff {
                crash_script()
            } else {
                free_script()
            },
            request: http_restart(false),
            publish: Some(TestPublish::new(Write::HoldLock)),
            in_backoff,
            allowance: Duration::from_secs(20),
            childless: false,
            sigterm_errno: None,
        }
    }

    /// The cut starts when the pending marker decides the exit, so T1's bound is 250 ms past the
    /// later of the cut call and the budget's cut, capped for T2 to T4. The bound asserted is
    /// the join end the cut recorded, checked against that rule.
    fn assert_stalled_restart_detached(lines: &Lines, probe: &Probe, seen: &Detached) {
        let pending: Vec<_> = PENDING_LINES
            .iter()
            .flat_map(|line| warned_at(lines, line))
            .collect();
        assert_eq!(pending.len(), 1, "one pending-marker line: {pending:?}");
        let join_end = seen.join_end.expect("the stop cut the periodic work");
        let floor = pending[0].max(std_at(cut_at(seen.t0)));
        assert!(
            std_at(join_end) >= floor + MARGIN,
            "the cut's T1 join ends 250 ms past the later of the decision and the cut: {:?} \
             against that",
            std_at(join_end).saturating_duration_since(floor)
        );
        let bound = std_at(join_end);
        assert!(probe.gate.entered(), "the step's drop blocked on its gate");
        let t1 = warned_at(lines, T1_LINE);
        assert!(
            t1.len() == 1 && t1[0] >= pending[0] && t1[0] <= bound + TOLERANCE,
            "the T1 line is logged once, by T1's bound: {:?} against it",
            t1.iter()
                .map(|at| at.saturating_duration_since(bound))
                .collect::<Vec<_>>()
        );
        assert!(
            seen.released_while_held,
            "T2 released the lease while the step was still held on its gate"
        );
        assert!(seen.ended, "the lifetime ended: {:?}", seen.exit);
        assert!(
            seen.ended_at <= bound + TOLERANCE,
            "the lifetime ended by T1's bound: took {:?} past it",
            seen.ended_at.saturating_duration_since(bound)
        );
        assert_eq!(
            seen.exit.as_ref().ok(),
            Some(&SupervisorExit::Stopped),
            "a pending marker stops although the committed intent was a restart: {:?}",
            seen.exit
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_stopped_by_a_stalled_marker_at_w5_cuts_and_detaches_a_held_native()
    -> anyhow::Result<()> {
        // test-quality: allow NO_ASSERTION -- held_case runs assert_stalled_restart_detached
        held_case(
            Hold::BlockDrop,
            stalled_restart(false),
            assert_stalled_restart_detached,
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_in_the_backoff_stopped_by_a_stalled_marker_cuts_and_detaches_a_held_native()
    -> anyhow::Result<()> {
        // test-quality: allow NO_ASSERTION -- held_case runs assert_stalled_restart_detached
        held_case(
            Hold::BlockDrop,
            stalled_restart(true),
            assert_stalled_restart_detached,
        )
        .await
    }

    /// A cut decided after its budget's deadline still gives the aborted tasks T1 from the
    /// decision, so a native that ends at its stop signal is not reported left behind.
    fn assert_late_cut_joined(lines: &Lines, _: &Probe, seen: &Detached) {
        assert!(
            warned_at(lines, T1_LINE).is_empty(),
            "no T1 line for a native that ended at its stop signal"
        );
        assert!(seen.ended, "the lifetime ended: {:?}", seen.exit);
        assert_eq!(
            seen.exit.as_ref().ok(),
            Some(&SupervisorExit::Stopped),
            "{:?}",
            seen.exit
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_stopped_by_a_stalled_marker_at_w5_joins_a_healthy_native_inside_t1()
    -> anyhow::Result<()> {
        // test-quality: allow NO_ASSERTION -- held_case runs assert_late_cut_joined
        held_case(
            Hold::Linger(Duration::ZERO),
            stalled_restart(false),
            assert_late_cut_joined,
        )
        .await
    }

    /// A childless lifetime has no worker to respawn, so a committed Restart ends it: the
    /// lease's periodic work is cut under that stop's budget.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_in_a_childless_lifetime_cuts_and_detaches_a_held_native() -> anyhow::Result<()>
    {
        // test-quality: allow NO_ASSERTION -- held_case runs assert_detached
        let setup = Setup {
            script: free_script(),
            request: http_restart(false),
            publish: None,
            in_backoff: false,
            allowance: Duration::from_secs(5),
            childless: true,
            sigterm_errno: None,
        };
        held_case(Hold::BlockDrop, setup, assert_detached).await
    }

    /// The settle line T1 logs when a heartbeat is still in flight at its end.
    const SETTLE_LINE: &str = "the heartbeat settle exceeded its teardown allocation";

    /// J18: a cut late enough to be capped ends T1 at the teardown less T2 to T4, and the
    /// heartbeat settle shares that one deadline. A stop committed 29.1 s back is cut at once
    /// under the cap; a native whose abort blocks holds the join to it, and a heartbeat queued on
    /// a held lease lock is still in flight there, so the settle is cut at the same end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_heartbeat_settles_by_the_capped_late_cuts_t1_end() -> anyhow::Result<()> {
        hub_case(async move |hub| {
            let lines = logs();
            let mut lease = hub.lease()?;
            anyhow::ensure!(lease.try_acquire().await?, "the case acquires the lease");
            let lease = Arc::new(NamedLock::new(lease));
            let tempdir = tempfile::tempdir()?;
            let probe = Probe::new(Hold::BlockDrop);
            let _release = OpenOnDrop(Arc::clone(&probe));
            let mut supervisor = cut_supervisor(
                tempdir.path(),
                &probe,
                Some(Arc::clone(&lease)),
                &free_script(),
            )
            .without_child();
            supervisor.config.heartbeat_interval = Duration::from_millis(100);
            // A heartbeat that waits one interval on the held lock publishes the wait.
            supervisor.config.report_interval = supervisor.config.heartbeat_interval;
            let mut waits = supervisor.subscribe_wait();
            let control = supervisor.stop_control();
            let life = Lifetime::new();
            let (exit, t0) = life
                .run(&mut supervisor, async {
                    assert!(
                        wait_until(ADMIT_WAIT, || probe.runs() == 1).await,
                        "the native step runs at the lease's start"
                    );
                    let hold = lease.lock_as("an admin request").await;
                    let queued = waits.wait_for(|wait| {
                        wait.as_deref()
                            .is_some_and(|line| line.ends_with("held by an admin request"))
                    });
                    assert!(
                        matches!(tokio::time::timeout(ADMIT_WAIT, queued).await, Ok(Ok(_))),
                        "a heartbeat queues on the held lock"
                    );
                    let t0 = Instant::now()
                        .checked_sub(Duration::from_millis(29_100))
                        .expect("the clock reaches 29.1 s back");
                    let reservation = control.begin(t0).expect("the idle control reserves");
                    assert!(reservation.hand_off(signal_request()).is_ok());
                    let budget = budget::StopBudget::starting(t0);
                    open_late(&probe, budget.teardown);
                    assert!(
                        wait_until(SPAWN_WAIT, || life.exited()).await,
                        "the lifetime ended"
                    );
                    probe.gate.open();
                    drop(hold);
                    t0
                })
                .await;
            assert_eq!(
                exit.as_ref().ok(),
                Some(&SupervisorExit::Stopped),
                "{exit:?}"
            );
            let capped = t0 + budget::TEARDOWN_END
                - (budget::T2_LEASE + budget::T3_GUARD + budget::T4_SERVICES);
            assert_eq!(
                supervisor.cut_join_end(),
                Some(capped),
                "the late cut's T1 ends at the teardown less T2 to T4"
            );
            let t1 = warned_at(&lines, T1_LINE);
            assert_eq!(
                t1.len(),
                1,
                "the held native's join ran to T1's end: {t1:?}"
            );
            let settled = warned_at(&lines, SETTLE_LINE);
            assert_eq!(
                settled.len(),
                1,
                "the held heartbeat was cut at T1's end: {settled:?}"
            );
            // Both ends land at the cut's T1 end, within the scheduling slack of a wake at a
            // deadline. A settle given its own T1_JOBS from the join's end lands a whole T1_JOBS
            // later, past that slack.
            let end = std_at(capped);
            for (what, at) in [("join", t1[0]), ("settle", settled[0])] {
                let past = at.saturating_duration_since(end);
                assert!(
                    at >= end && past < HANDLER_SLACK,
                    "the {what} ends at the cut's T1 end, so T2 to T4 keep their time: it ended \
                     {past:?} past it"
                );
            }
            Ok(())
        })
        .await
    }

    /// The failed SIGTERM stays the lifetime's error through the cut.
    fn assert_sigterm_error_detached(lines: &Lines, probe: &Probe, seen: &Detached) {
        assert_cut_detached(lines, probe, seen);
        let error = seen.exit.as_ref().err().map(|error| format!("{error:#}"));
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.contains("os error 1")),
            "the lifetime's error is the SIGTERM's EPERM: {:?}",
            seen.exit
        );
    }

    /// A committed Restart whose SIGTERM fails ends the lifetime with that error: the lease's
    /// periodic work is cut under the stop's budget, and T2 releases the lease.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_whose_sigterm_fails_cuts_and_detaches_a_held_native() -> anyhow::Result<()> {
        // test-quality: allow NO_ASSERTION -- held_case runs assert_sigterm_error_detached
        let setup = Setup {
            script: free_script(),
            request: http_restart(false),
            publish: None,
            in_backoff: false,
            allowance: Duration::from_secs(5),
            childless: false,
            sigterm_errno: Some(libc::EPERM),
        };
        held_case(Hold::BlockDrop, setup, assert_sigterm_error_detached).await
    }

    /// R4's bound for a drain with no stop budget.
    const DRAIN_BOUND: Duration = Duration::from_secs(35);
    /// R4's bound for a lost lease's abort.
    const LOSS_BOUND: Duration = Duration::from_secs(5);
    /// How long a lease session's death takes to fail the 1 s heartbeat.
    const LOSS_DETECTION: Duration = Duration::from_secs(2);
    /// R4's line when the aborted tasks are still joining 250 ms past the stop bound.
    const DETACH_LINE: &str = "aborted periodic tasks did not finish inside 250 ms; detaching them";

    /// A lease end no committed stop cuts, so only the lease driver's own bound ends its work.
    #[derive(Clone, Copy)]
    enum Uncut {
        /// SIGTERM with no committed stop: the drain's 35 s bound.
        Signal,
        /// The lease session dies and another daemon takes the lease: the loss's 5 s bound.
        TakeOver,
    }

    /// What an uncut case saw, with the native step held on its gate throughout.
    struct UncutRun {
        exit: anyhow::Result<SupervisorExit>,
        /// The signal, or the lease session's termination.
        began: std::time::Instant,
        /// Signal: a standby acquired the lease. TakeOver: the successor's lease still
        /// heartbeats after the predecessor ended. Either way, while the step was still held.
        lease_ok_while_held: bool,
        ended: bool,
        ended_at: std::time::Instant,
        runs: usize,
    }

    /// Ends a childless lifetime holding a hub lease by `end` while its native step's drop
    /// blocks, then checks the post-abort join is bounded at 250 ms past the driver's bound.
    async fn uncut_case(end: Uncut) -> anyhow::Result<()> {
        hub_case(async move |hub| {
            let lines = logs();
            let mut lease = hub.lease()?;
            anyhow::ensure!(lease.try_acquire().await?, "the case acquires the lease");
            let lease_name = lease.application_name().to_owned();
            let lease = Arc::new(NamedLock::new(lease));
            let tempdir = tempfile::tempdir()?;
            let home = tempdir.path();
            let probe = Probe::new(Hold::BlockDrop);
            let _release = OpenOnDrop(Arc::clone(&probe));
            let mut supervisor =
                cut_supervisor(home, &probe, Some(lease), &free_script()).without_child();
            let mut next = hub.lease()?;
            let life = Lifetime::new();
            let (exit, observed) = life
                .run(&mut supervisor, async {
                    assert!(
                        wait_until(ADMIT_WAIT, || probe.runs() == 1).await,
                        "the native step runs at the lease's start"
                    );
                    let began = std::time::Instant::now();
                    let bound = match end {
                        Uncut::Signal => {
                            life.signal();
                            DRAIN_BOUND
                        }
                        Uncut::TakeOver => {
                            hub.terminate_own_lease_session(&lease_name)
                                .await
                                .expect("the case's lease session is terminated");
                            LOSS_BOUND + LOSS_DETECTION
                        }
                    };
                    let ceiling = began + bound + MARGIN + Duration::from_secs(5);
                    // A join that blocks keeps the lifetime from ending, so another thread opens
                    // the gate late; the case then fails, not hangs.
                    let watchdog = Arc::clone(&probe);
                    let wake = ceiling + Duration::from_secs(10);
                    std::thread::spawn(move || {
                        std::thread::sleep(
                            wake.saturating_duration_since(std::time::Instant::now()),
                        );
                        watchdog.gate.open();
                    });
                    // The lifetime's end is stamped beside the acquire loop, so a slow acquire
                    // does not move it.
                    let acquire = async {
                        let mut acquired = false;
                        while !acquired && std::time::Instant::now() < ceiling {
                            acquired = next.try_acquire().await.unwrap_or(false);
                            if !acquired {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                        acquired
                    };
                    let exit_wait = async {
                        let left = ceiling.saturating_duration_since(std::time::Instant::now());
                        let ended = wait_until(left, || life.exited()).await;
                        (ended, std::time::Instant::now())
                    };
                    let (acquired, (ended, ended_at)) = tokio::join!(acquire, exit_wait);
                    let lease_ok = match end {
                        Uncut::Signal => acquired,
                        Uncut::TakeOver => acquired && ended && next.heartbeat().await.is_ok(),
                    };
                    let lease_ok_while_held = lease_ok && !probe.gate.is_open();
                    let runs = probe.runs();
                    probe.gate.open();
                    (began, lease_ok_while_held, ended, ended_at, runs)
                })
                .await;
            let (began, lease_ok_while_held, ended, ended_at, runs) = observed;
            let seen = UncutRun {
                exit,
                began,
                lease_ok_while_held,
                ended,
                ended_at,
                runs,
            };
            assert_uncut_detached(end, &lines, &probe, &seen);
            Ok(())
        })
        .await
    }

    fn assert_uncut_detached(end: Uncut, lines: &Lines, probe: &Probe, seen: &UncutRun) {
        let (bound, slack, exit) = match end {
            Uncut::Signal => (DRAIN_BOUND, TOLERANCE, SupervisorExit::Stopped),
            Uncut::TakeOver => (
                LOSS_BOUND,
                LOSS_DETECTION + TOLERANCE,
                SupervisorExit::LeaseLost,
            ),
        };
        assert!(probe.gate.entered(), "the step's drop blocked on its gate");
        let outlived = warned_at(lines, OUTLIVED);
        assert!(
            outlived.len() == 1
                && outlived[0] >= seen.began + bound
                && outlived[0] <= seen.began + bound + slack,
            "R4's warn line is logged once, at the driver's bound: {:?} past the start",
            outlived
                .iter()
                .map(|at| at.saturating_duration_since(seen.began))
                .collect::<Vec<_>>()
        );
        // The bound's end comes after `began` and no later than R4's line, so the detach is
        // pinned from below by the earliest bound and from above by the line.
        let detached = warned_at(lines, DETACH_LINE);
        assert!(
            detached.len() == 1
                && detached[0] >= seen.began + bound + MARGIN
                && detached[0] >= outlived[0]
                && detached[0] <= outlived[0] + MARGIN + TOLERANCE,
            "the detach line is logged once, 250 ms past the bound: {:?} past the bound",
            detached
                .iter()
                .map(|at| at.saturating_duration_since(outlived[0]))
                .collect::<Vec<_>>()
        );
        assert!(seen.ended, "the lifetime ended: {:?}", seen.exit);
        assert!(
            seen.ended_at <= outlived[0] + MARGIN + TOLERANCE,
            "the lifetime ended by 250 ms past the bound: took {:?} past it",
            seen.ended_at.saturating_duration_since(outlived[0])
        );
        assert!(
            seen.lease_ok_while_held,
            "the lease went on to its next holder while the step was still held on its gate"
        );
        assert_eq!(seen.runs, 1, "no step was admitted after the end began");
        assert_eq!(seen.exit.as_ref().ok(), Some(&exit), "{:?}", seen.exit);
    }

    /// A shutdown with no committed stop drains the lease's work under R4's 35 s bound; a
    /// native whose abort blocks is detached 250 ms past it and T2 releases the lease.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn signal_without_a_committed_stop_detaches_a_held_native_past_the_drain_bound()
    -> anyhow::Result<()> {
        // test-quality: allow NO_ASSERTION -- uncut_case runs assert_uncut_detached
        uncut_case(Uncut::Signal).await
    }

    /// A lease taken over by a successor aborts the old lease's work under R4's 5 s bound; a
    /// native whose abort blocks is detached 250 ms past it, and the successor keeps its lease.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lease_taken_over_detaches_a_held_native_past_the_loss_bound() -> anyhow::Result<()> {
        // test-quality: allow NO_ASSERTION -- uncut_case runs assert_uncut_detached
        uncut_case(Uncut::TakeOver).await
    }
}
