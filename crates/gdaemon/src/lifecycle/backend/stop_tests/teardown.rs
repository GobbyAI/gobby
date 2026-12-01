//! gdaemon's own teardown after a committed stop: T1 to T3 each end at their allocation, counted
//! from the phase's start, a signal stop's clock starts at the signal, and Python mode keeps its
//! unbounded teardown. T4 is tested beside `ActiveServices`.

use futures_util::future::BoxFuture;
use tokio::time::timeout;

use super::*;
use crate::admin_lifecycle::ports::{HandoffGuard, HeldLease, PortUnavailable};
use crate::lease::NamedLock;
use crate::lifecycle::backend::LeaseScoped;
use crate::lifecycle::shutdown_intent::ExitReadHold;
use crate::startup::gate::tests::hub::hub_case;

/// Scheduling slack on a loaded host.
const TOLERANCE: Duration = Duration::from_millis(500);
/// How long an unbounded phase runs on, past every allocation here.
const SLOW: Duration = Duration::from_secs(4);

/// Lease-scoped work whose end takes `takes`.
#[derive(Default)]
struct Scope {
    takes: Duration,
    entered: Option<Instant>,
    finished: bool,
}

impl Scope {
    fn taking(takes: Duration) -> Self {
        Self {
            takes,
            ..Self::default()
        }
    }

    fn entered(&self) -> Instant {
        self.entered.expect("the scoped end ran")
    }
}

impl LeaseScoped for Scope {
    fn admit(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn end(&mut self, _exit: Option<SupervisorExit>) {
        self.entered = Some(Instant::now());
        tokio::time::sleep(self.takes).await;
        self.finished = true;
    }
}

/// One lifetime's exit, and when it returned.
struct Ended {
    exit: anyhow::Result<SupervisorExit>,
    at: Instant,
}

impl Ended {
    fn assert_stopped(&self) {
        assert_eq!(
            self.exit.as_ref().ok(),
            Some(&SupervisorExit::Stopped),
            "{:?}",
            self.exit
        );
    }
}

/// Runs the lifetime with `scope` beside `observe`.
async fn run_scoped<T>(
    supervisor: &mut BackendSupervisor,
    life: &Lifetime,
    scope: &mut Scope,
    observe: impl Future<Output = T>,
) -> (Ended, T) {
    let lifetime = async {
        let exit = supervisor
            .run_ending(life.shutdown.subscribe(), scope)
            .await;
        life.exited.store(true, Ordering::SeqCst);
        Ended {
            exit,
            at: Instant::now(),
        }
    };
    tokio::join!(lifetime, observe)
}

/// A Rust-mode supervisor that runs no worker.
fn childless(home: &Path) -> BackendSupervisor {
    stop_supervisor(home, &json!({})).without_child()
}

/// Waits until a childless lifetime holds.
async fn holding(status: &mut watch::Receiver<BackendStatus>) -> bool {
    let held = status.wait_for(|status| matches!(status, BackendStatus::Stopped));
    tokio::time::timeout(SPAWN_WAIT, held)
        .await
        .is_ok_and(|seen| seen.is_ok())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_t1_ends_at_a_quarter_second() {
    let home = tempfile::tempdir().expect("a temporary home");
    let mut supervisor = childless(home.path());
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let mut scope = Scope::taking(SLOW);
    let (ended, ()) = run_scoped(&mut supervisor, &life, &mut scope, async {
        assert!(holding(&mut status).await, "the lifetime holds");
        commit(&control, signal_request());
    })
    .await;
    ended.assert_stopped();
    let took = ended.at - scope.entered();
    assert!(
        took >= budget::T1_JOBS && took <= budget::T1_JOBS + TOLERANCE,
        "T1 ended the slow scoped end at its allocation: took {took:?}"
    );
    assert!(!scope.finished, "the scoped end was left behind");
}

/// The release waits for a lease lock another caller holds, with a heartbeat queued on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t2_ends_at_one_second() -> anyhow::Result<()> {
    hub_case(async |hub| {
        let mut lease = hub.lease()?;
        anyhow::ensure!(lease.try_acquire().await?, "the case acquires the lease");
        let lease = Arc::new(NamedLock::new(lease));
        let home = tempfile::tempdir()?;
        let mut supervisor = childless(home.path());
        supervisor.lease = Some(Arc::clone(&lease));
        supervisor.config.heartbeat_interval = Duration::from_millis(100);
        let control = supervisor.stop_control();
        let mut status = supervisor.subscribe();
        let life = Lifetime::new();
        let mut scope = Scope::default();
        let (ended, ()) = run_scoped(&mut supervisor, &life, &mut scope, async {
            assert!(holding(&mut status).await, "the lifetime holds");
            let hold = lease.lock_as("an admin request").await;
            // test-quality: allow SLEEP_IN_TEST -- Let a heartbeat queue on the held lock.
            tokio::time::sleep(Duration::from_millis(300)).await;
            commit(&control, signal_request());
            life.wait(SLOW, || false).await;
            drop(hold);
        })
        .await;
        ended.assert_stopped();
        let took = ended.at - scope.entered();
        assert!(
            took >= budget::T2_LEASE && took <= budget::T1_JOBS + budget::T2_LEASE + TOLERANCE,
            "T1 left the heartbeat and T2 the lock wait at their allocations: took {took:?}"
        );
        Ok(())
    })
    .await
}

/// A guard whose release never answers.
struct StuckGuard;

impl HeldLease for StuckGuard {
    fn release(self: Box<Self>, _: Instant) -> BoxFuture<'static, Result<(), PortUnavailable>> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t3_guard_release_ends_at_a_quarter_second() {
    let lines = logs();
    let home = tempfile::tempdir().expect("a temporary home");
    let mut supervisor = childless(home.path());
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let mut scope = Scope::default();
    let (ended, ()) = run_scoped(&mut supervisor, &life, &mut scope, async {
        assert!(holding(&mut status).await, "the lifetime holds");
        let reservation = control
            .begin(Instant::now())
            .expect("the idle control reserves")
            .with_guard(HandoffGuard::new(Box::new(StuckGuard)));
        assert!(reservation.hand_off(signal_request()).is_ok());
    })
    .await;
    ended.assert_stopped();
    let took = ended.at - scope.entered();
    assert!(
        took >= budget::T3_GUARD && took <= budget::T3_GUARD + TOLERANCE,
        "T3 ended the stuck release at its allocation: took {took:?}"
    );
    assert_eq!(lines.warned("handoff guard lost before release").len(), 1);
}

/// The allocations run from the worker's reap, not from its 28 s deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teardown_after_early_worker_exit_starts_at_exit() {
    let lines = logs();
    let home = tempfile::tempdir().expect("a temporary home");
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = stop_supervisor(home.path(), &script);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let mut scope = Scope::taking(SLOW);
    let (ended, ()) = run_scoped(&mut supervisor, &life, &mut scope, async {
        assert!(attached(&ops, home.path()).await, "generation 1 attached");
        commit(&control, signal_request());
    })
    .await;
    ended.assert_stopped();
    let reaped = lines
        .phase_at("stop phase worker_reaped")
        .expect("the worker was reaped");
    let took = ended.at.into_std().saturating_duration_since(reaped);
    assert!(
        took >= budget::T1_JOBS && took <= budget::T1_JOBS + TOLERANCE,
        "the teardown ran its allocation from the reap: took {took:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_stop_t0_is_signal_arrival_during_spawn() {
    let home = tempfile::tempdir().expect("a temporary home");
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let (hold, held) = watch::channel(true);
    let parked = Arc::new(tokio::sync::Notify::new());
    let mut supervisor = stop_supervisor(home.path(), &script);
    supervisor.spawn_hold = Some(ExitReadHold {
        held,
        parked: Arc::clone(&parked),
    });
    let control = supervisor.stop_control();
    let life = Lifetime::new();
    let (exit, (arrival, at_hold, committed)) = life
        .run(&mut supervisor, async {
            assert!(
                timeout(SPAWN_WAIT, parked.notified()).await.is_ok(),
                "the spawn is held"
            );
            let arrival = Instant::now();
            control.commit_signal(arrival);
            let at_hold = *control.exit_intent().borrow();
            life.signal();
            // test-quality: allow SLEEP_IN_TEST -- The held spawn the signal's clock must not trail.
            tokio::time::sleep(Duration::from_secs(1)).await;
            hold.send_replace(false);
            let mut intent = control.exit_intent();
            let committed = timeout(SPAWN_WAIT, intent.wait_for(Option::is_some))
                .await
                .ok()
                .and_then(|seen| seen.ok().and_then(|budget| *budget));
            (arrival, at_hold, committed)
        })
        .await;
    assert_eq!(
        at_hold.map(|budget| budget.t0),
        Some(arrival),
        "the stop committed at the signal, while the spawn was held"
    );
    assert_eq!(
        committed.map(|budget| budget.t0),
        Some(arrival),
        "the supervisor's arm kept the signal's clock"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "{exit:?}"
    );
    assert_eq!(marker_files(home.path()), [None, None]);
}

/// A writer stalled inside its renames drops the marker, never the request's terminal drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_publication_stop_with_terminals_keeps_its_drain() {
    for with_worker in [true, false] {
        let home = tempfile::tempdir().expect("a temporary home");
        let publish = TestPublish::new(Write::HoldLock);
        let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
        let mut supervisor = stop_supervisor(home.path(), &script)
            .with_worker_wait(Duration::from_secs(2))
            .with_marker_publish(Arc::clone(&publish) as _);
        if !with_worker {
            supervisor = supervisor.without_child();
        }
        let control = supervisor.stop_control();
        let ops = supervisor.worker_ops();
        let mut status = supervisor.subscribe();
        let life = Lifetime::new();
        let (exit, ()) = life
            .run(&mut supervisor, async {
                if with_worker {
                    assert!(attached(&ops, home.path()).await, "generation 1 attached");
                } else {
                    assert!(holding(&mut status).await, "the lifetime holds");
                }
                let request = http_request(
                    StopIntent::Stop,
                    true,
                    "http_shutdown",
                    MarkerIntent::Stop,
                    json!({ "drain_terminals": true }),
                );
                commit(&control, request);
                life.wait(SPAWN_WAIT, || false).await;
                publish.release();
            })
            .await;
        assert_eq!(
            exit.as_ref().ok(),
            Some(&SupervisorExit::StopTerminals),
            "with_worker {with_worker}: {exit:?}"
        );
    }
}

/// Python mode commits no stop, so its teardown waits out its scoped end and its lease lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_mode_teardown_unchanged() -> anyhow::Result<()> {
    hub_case(async |hub| {
        let mut lease = hub.lease()?;
        anyhow::ensure!(lease.try_acquire().await?, "the case acquires the lease");
        let lease = Arc::new(NamedLock::new(lease));
        let home = tempfile::tempdir()?;
        let mut config = stop_config(home.path(), &json!({}));
        config.heartbeat_interval = Duration::from_secs(60);
        let mut supervisor = BackendSupervisor::with_runner(
            Some(Arc::clone(&lease)),
            claim(home.path()),
            config,
            RunnerMode::Python,
        )
        .without_child();
        let mut status = supervisor.subscribe();
        let life = Lifetime::new();
        let mut scope = Scope::taking(Duration::from_secs(1));
        let (ended, released) = run_scoped(&mut supervisor, &life, &mut scope, async {
            assert!(holding(&mut status).await, "the lifetime holds");
            let hold = lease.lock_as("an admin request").await;
            life.signal();
            // test-quality: allow SLEEP_IN_TEST -- Hold the lock past every Rust-mode allocation.
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert!(
                !life.exited(),
                "the lifetime still waits for the lease lock"
            );
            drop(hold);
            Instant::now()
        })
        .await;
        ended.assert_stopped();
        assert!(scope.finished, "the scoped end ran to its own end");
        assert!(ended.at >= released, "the release waited for the lock");
        assert!(supervisor.teardown_end(budget::T4_SERVICES).is_none());
        anyhow::ensure!(
            hub.lease()?.try_acquire().await?,
            "the lifetime released its lease"
        );
        Ok(())
    })
    .await
}
