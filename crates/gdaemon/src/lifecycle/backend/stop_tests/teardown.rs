//! gdaemon's own teardown after a committed stop: T2 and T3 each end at their allocation, a
//! signal stop's clock starts at the signal, and Python mode keeps its unbounded teardown. T1's
//! bound and its clock from the reap are tested in `cut`; T4 beside `ActiveServices`.

use futures_util::future::BoxFuture;
use tokio::time::timeout;

use super::*;
use crate::admin_lifecycle::ports::{HandoffGuard, HeldLease, PortUnavailable};
use crate::lease::NamedLock;
use crate::lifecycle::shutdown_intent::ExitReadHold;
use crate::startup::gate::tests::hub::hub_case;

/// Scheduling slack on a loaded host.
const TOLERANCE: Duration = Duration::from_millis(500);
/// How long an unbounded phase runs on, past every allocation here.
const SLOW: Duration = Duration::from_secs(4);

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

/// Runs the lifetime beside `observe`.
async fn run_timed<T>(
    supervisor: &mut BackendSupervisor,
    life: &Lifetime,
    observe: impl Future<Output = T>,
) -> (Ended, T) {
    let lifetime = async {
        let exit = supervisor.run(life.shutdown.subscribe()).await;
        life.exited.get_or_init(std::time::Instant::now);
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
        let (ended, committed) = run_timed(&mut supervisor, &life, async {
            assert!(holding(&mut status).await, "the lifetime holds");
            let hold = lease.lock_as("an admin request").await;
            // test-quality: allow SLEEP_IN_TEST -- Let a heartbeat queue on the held lock.
            tokio::time::sleep(Duration::from_millis(300)).await;
            let committed = Instant::now();
            commit(&control, signal_request());
            life.wait(SLOW, || false).await;
            drop(hold);
            committed
        })
        .await;
        ended.assert_stopped();
        let took = ended.at - committed;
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
    let (ended, committed) = run_timed(&mut supervisor, &life, async {
        assert!(holding(&mut status).await, "the lifetime holds");
        let committed = Instant::now();
        let reservation = control
            .begin(committed)
            .expect("the idle control reserves")
            .with_guard(HandoffGuard::new(Box::new(StuckGuard)));
        assert!(reservation.hand_off(signal_request()).is_ok());
        committed
    })
    .await;
    ended.assert_stopped();
    let took = ended.at - committed;
    assert!(
        took >= budget::T3_GUARD && took <= budget::T3_GUARD + TOLERANCE,
        "T3 ended the stuck release at its allocation: took {took:?}"
    );
    assert_eq!(lines.warned("handoff guard lost before release").len(), 1);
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

/// Python mode commits no stop, so its teardown waits out its lease lock.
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
        let (ended, released) = run_timed(&mut supervisor, &life, async {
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
