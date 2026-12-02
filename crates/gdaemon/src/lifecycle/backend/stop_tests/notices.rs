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

/// A handoff guard whose release is recorded.
struct RecordingGuard(Events);

impl HeldLease for RecordingGuard {
    fn release(
        self: Box<Self>,
        _deadline: Instant,
    ) -> BoxFuture<'static, Result<(), PortUnavailable>> {
        lock(&self.0).push("guard");
        Box::pin(async { Ok(()) })
    }
}

/// What one childless lifetime ended by `request` recorded, and its marker files.
struct Childless {
    events: Vec<&'static str>,
    exit: SupervisorExit,
    markers: [Option<Vec<u8>>; 2],
}

async fn childless_stop(request: StopRequest, delay: Duration) -> Childless {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let events = Events::default();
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
    let (exit, ()) = life
        .run(&mut supervisor, async {
            let held = status.wait_for(|status| matches!(status, BackendStatus::Stopped));
            let held = tokio::time::timeout(ADMIT_WAIT, held).await;
            assert!(held.is_ok_and(|seen| seen.is_ok()), "the lifetime holds");
            let guard = HandoffGuard::new(Box::new(RecordingGuard(Arc::clone(&events))));
            let reservation = control
                .begin(Instant::now())
                .expect("an idle supervisor's control reserves the stop")
                .with_guard(guard);
            if reservation.hand_off(request).is_err() {
                panic!("the running supervisor receives the committed stop");
            }
            life.wait(ADMIT_WAIT, || life.exited()).await;
        })
        .await;
    let events = lock(&events).clone();
    Childless {
        events,
        exit: exit.expect("the lifetime ends cleanly"),
        markers: marker_files(home),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn childless_restart_sends_hold_before_marker_and_teardown() {
    let restart = childless_stop(http_restart(false), Duration::ZERO).await;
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
    let restart = childless_stop(http_restart(false), budget::MARKER_IO * 2).await;
    assert_eq!(restart.events, ["hold", "marker", "guard"]);
    assert!(
        restart.markers.iter().all(Option::is_some),
        "both marker files were published after a slow HOLD"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn childless_stop_sends_no_hold() {
    let stop = childless_stop(http_stop(), Duration::ZERO).await;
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
            let guard = HandoffGuard::new(Box::new(RecordingGuard(Arc::clone(&events))));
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
