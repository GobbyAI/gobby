//! HOLD in a restart with no worker alive: the driver sends it through the notices port before
//! the marker and before the handoff guard's release, and a plain stop sends none. The worker
//! form's HOLD is Python's own, so a stop with a worker never calls the port.

use futures_util::future::BoxFuture;

use super::*;
use crate::admin_lifecycle::ports::{HandoffGuard, HeldLease, Notice, NoticePort, PortUnavailable};

/// One shared record of the driver's effects, in the order they ran.
type Events = Arc<Mutex<Vec<&'static str>>>;

/// A notices port that records each notice, then takes `delay` to answer.
struct RecordingNotices {
    events: Events,
    delay: Duration,
}

impl NoticePort for RecordingNotices {
    fn send(&self, notice: Notice, _deadline: Instant) -> BoxFuture<'_, ()> {
        lock(&self.events).push(match notice {
            Notice::Hold => "hold",
            Notice::Back => "back",
        });
        Box::pin(tokio::time::sleep(self.delay))
    }
}

/// The real marker write, recorded as it begins.
struct RecordingPublish(Events);

impl MarkerPublish for RecordingPublish {
    fn publish(
        &self,
        home: &Path,
        slot: &MarkerSlot,
        stop_id: u64,
        source: &str,
        intent: MarkerIntent,
        details: Option<Map<String, Value>>,
    ) -> std::io::Result<Published> {
        lock(&self.0).push("marker");
        publish_intent(home, slot, stop_id, source, intent, details)
    }
}

/// The deadline a handoff guard's release was given, once it ran.
type Deadline = Arc<Mutex<Option<Instant>>>;

/// A handoff guard whose release, and the deadline it was given, are recorded.
struct RecordingGuard {
    events: Events,
    deadline: Deadline,
}

impl HeldLease for RecordingGuard {
    fn release(
        self: Box<Self>,
        deadline: Instant,
    ) -> BoxFuture<'static, Result<(), PortUnavailable>> {
        lock(&self.events).push("guard");
        *lock(&self.deadline) = Some(deadline);
        Box::pin(async { Ok(()) })
    }
}

/// What one childless lifetime ended by `request` recorded, and its marker files.
struct Childless {
    events: Vec<&'static str>,
    exit: SupervisorExit,
    markers: [Option<Vec<u8>>; 2],
    /// The stop's t0.
    t0: Instant,
    /// The deadline the handoff guard's release was given.
    guard_deadline: Option<Instant>,
}

/// One childless lifetime ended by `request`, committed with a t0 `backdate` before the commit,
/// whose HOLD takes `delay` to answer.
async fn childless_stop(request: StopRequest, delay: Duration, backdate: Duration) -> Childless {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let events = Events::default();
    let deadline = Deadline::default();
    let mut supervisor = stop_supervisor(home, &json!({}))
        .without_child()
        .with_marker_publish(Arc::new(RecordingPublish(Arc::clone(&events))))
        .with_notices(Arc::new(RecordingNotices {
            events: Arc::clone(&events),
            delay,
        }));
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, t0) = life
        .run(&mut supervisor, async {
            let held = status.wait_for(|status| matches!(status, BackendStatus::Stopped));
            let held = tokio::time::timeout(ADMIT_WAIT, held).await;
            assert!(held.is_ok_and(|seen| seen.is_ok()), "the lifetime holds");
            let guard = HandoffGuard::new(Box::new(RecordingGuard {
                events: Arc::clone(&events),
                deadline: Arc::clone(&deadline),
            }));
            let t0 = Instant::now()
                .checked_sub(backdate)
                .expect("the clock reaches the backdated t0");
            let reservation = control
                .begin(t0)
                .expect("an idle supervisor's control reserves the stop")
                .with_guard(guard);
            if reservation.hand_off(request).is_err() {
                panic!("the running supervisor receives the committed stop");
            }
            life.wait(ADMIT_WAIT, || life.exited()).await;
            t0
        })
        .await;
    let events = lock(&events).clone();
    let guard_deadline = *lock(&deadline);
    Childless {
        events,
        exit: exit.expect("the lifetime ends cleanly"),
        markers: marker_files(home),
        t0,
        guard_deadline,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn childless_restart_sends_hold_before_marker_and_teardown() {
    let restart = childless_stop(http_restart(false), Duration::ZERO, Duration::ZERO).await;
    assert_eq!(
        restart.events,
        ["hold", "marker", "guard"],
        "HOLD is the driver's first effect: {:?}",
        restart.exit
    );
}

/// A HOLD slower than the marker's 0.4 s still leaves the marker its whole write: the driver
/// starts the marker's clock once HOLD returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_hold_still_writes_the_marker() {
    let restart = childless_stop(http_restart(false), budget::MARKER_IO * 2, Duration::ZERO).await;
    assert_eq!(restart.events, ["hold", "marker", "guard"]);
    assert!(
        restart.markers.iter().all(Option::is_some),
        "both marker files were published after a slow HOLD"
    );
}

/// A HOLD slower than MARKER_IO, inside NOTICE, still writes the marker, and the teardown end
/// stays t0 + TEARDOWN_END: only the marker's clock starts at HOLD's return. t0 is backdated so
/// the teardown ends T3_GUARD after the slow HOLD's earliest return. The guard's release, which
/// runs after HOLD returns, is then capped by the teardown end: it gets t0 + TEARDOWN_END, where
/// a teardown measured from HOLD's return would leave it now + T3_GUARD.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_hold_keeps_the_teardown_end_at_t0() {
    let lines = logs();
    let hold = budget::MARKER_IO * 2;
    assert!(budget::MARKER_IO < hold && hold < budget::NOTICE);
    let backdate = budget::TEARDOWN_END - (hold + budget::T3_GUARD);
    let restart = childless_stop(http_restart(false), hold, backdate).await;
    assert_eq!(restart.events, ["hold", "marker", "guard"]);
    let cut: Vec<_> = lines
        .daemon(tracing::Level::WARN)
        .into_iter()
        .filter(|line| line.message.starts_with("HOLD notice cut"))
        .collect();
    assert!(cut.is_empty(), "HOLD answered inside its bound: {cut:?}");
    assert!(
        restart.markers.iter().all(Option::is_some),
        "both marker files were published after a slow HOLD"
    );
    assert_eq!(
        restart.guard_deadline,
        Some(restart.t0 + budget::TEARDOWN_END),
        "the teardown end is t0 + TEARDOWN_END, not measured from HOLD's return"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn childless_stop_sends_no_hold() {
    let stop = childless_stop(http_stop(), Duration::ZERO, Duration::ZERO).await;
    assert_eq!(stop.exit, SupervisorExit::Stopped);
    assert_eq!(
        stop.events,
        ["marker", "guard"],
        "a plain stop sends no HOLD"
    );
}

/// A restart committed in a crash backoff has no worker alive either: the backoff's
/// `between_workers` takes it into the worker-less driver, which sends HOLD before the marker and
/// the guard's release, then respawns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backoff_restart_sends_hold_before_marker_and_teardown() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let events = Events::default();
    let mut supervisor = stop_supervisor(home, &crash_script())
        .with_marker_publish(Arc::new(RecordingPublish(Arc::clone(&events))))
        .with_notices(Arc::new(RecordingNotices {
            events: Arc::clone(&events),
            delay: Duration::ZERO,
        }));
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (_, (crashed, respawned, seen)) = life
        .run(&mut supervisor, async {
            let crashed = ready_ran(home, 1).await && backoff_entered(&mut status).await;
            let guard = HandoffGuard::new(Box::new(RecordingGuard {
                events: Arc::clone(&events),
                deadline: Deadline::default(),
            }));
            let reservation = control
                .begin(Instant::now())
                .expect("the backoff's control reserves the stop")
                .with_guard(guard);
            if reservation.hand_off(http_restart(false)).is_err() {
                panic!("the backing-off supervisor receives the committed restart");
            }
            let respawned = respawned(&life, &ops, home).await;
            // Before the lifetime's own end, which stops generation 2.
            let seen = lock(&events).clone();
            (crashed, respawned, seen)
        })
        .await;
    assert!(crashed, "spawn 1 crashed into the backoff");
    assert!(respawned, "the restart respawned generation 2");
    assert_eq!(
        seen,
        ["hold", "marker", "guard"],
        "HOLD is the backoff restart's first effect"
    );
}

/// The worker form leaves HOLD to Python: a restart with a worker never calls the port.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_restart_leaves_hold_to_python() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let events = Events::default();
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = stop_supervisor(home, &script)
        .with_marker_publish(Arc::new(RecordingPublish(Arc::clone(&events))))
        .with_notices(Arc::new(RecordingNotices {
            events: Arc::clone(&events),
            delay: Duration::ZERO,
        }));
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (_, respawned) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            commit(&control, http_restart(false));
            respawned(&life, &ops, home).await
        })
        .await;
    assert!(respawned, "the restart respawned generation 2");
    let events = lock(&events).clone();
    assert_eq!(events, ["marker"], "the worker form's HOLD is Python's own");
}
