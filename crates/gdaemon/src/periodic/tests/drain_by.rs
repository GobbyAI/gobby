//! `DriverHandle::drain_by`: the stop's deadline on the lease's periodic drain (J7, J11).

use std::sync::{Arc, Mutex};

use tracing_subscriber::layer::SubscriberExt as _;

use super::*;

const OUTLIVED: &str = "periodic tasks outlived their stop bound; aborting them";

/// One warn event: its message and its `pending` field.
#[derive(Debug, Clone, Default, PartialEq)]
struct Warn {
    message: String,
    pending: Option<String>,
}

impl tracing::field::Visit for Warn {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "pending" => self.pending = Some(format!("{value:?}")),
            _ => {}
        }
    }
}

/// Records every warn event of the current thread.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<Warn>>>);

impl Warnings {
    fn outlived(&self) -> Vec<Warn> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|warn| warn.message == OUTLIVED)
            .cloned()
            .collect()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut warn = Warn::default();
        event.record(&mut warn);
        self.0.lock().unwrap().push(warn);
    }
}

/// Captures this thread's warn events; the current-thread runtime runs every driver task here.
fn capture() -> (Warnings, tracing::subscriber::DefaultGuard) {
    let warnings = Warnings::default();
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::Registry::default().with(warnings.clone()),
    );
    (warnings, guard)
}

#[tokio::test(start_paused = true)]
async fn periodic_drain_by_a_past_deadline_cuts_at_once() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let (warnings, _guard) = capture();
    let (_registry, native, worker, handle) = busy_lease().await;
    assert_eq!(native.run_count(), 1, "the native step is running");

    let began = Instant::now();
    handle.drain_by(began).await;
    assert_eq!(
        began.elapsed(),
        Duration::ZERO,
        "nothing waits past the deadline"
    );
    assert_eq!(
        warnings.outlived().len(),
        1,
        "the warn line is still logged"
    );
    assert_eq!(
        native.dropped().len(),
        1,
        "the running native step was aborted"
    );
    let sent = worker.frames().len();
    sleep(100 * SECOND).await;
    assert_eq!(worker.frames().len(), sent, "no frame after the drain");
    assert_eq!(native.run_count(), 1, "no native run after the drain");
}

#[tokio::test(start_paused = true)]
async fn drain_by_cuts_the_join_at_its_deadline() {
    let (warnings, _guard) = capture();
    let (_registry, native, _worker, handle) = busy_lease().await;

    let began = Instant::now();
    handle.drain_by(began + 2 * SECOND).await;
    assert_eq!(
        began.elapsed(),
        2 * SECOND,
        "the join is cut at the deadline"
    );
    assert_eq!(
        warnings.outlived().len(),
        1,
        "the same warn line as at the 35 s bound"
    );
    assert_eq!(
        native.dropped().len(),
        1,
        "the running native step was aborted"
    );
}

#[tokio::test(start_paused = true)]
async fn drain_by_a_late_deadline_keeps_the_drains_own_bounds() {
    // Passes at red by design: a late deadline changes nothing about `drain`'s behaviour.
    let (warnings, _guard) = capture();
    let (_registry, native, _worker, handle) = busy_lease().await;

    let began = Instant::now();
    handle.drain_by(began + 100 * SECOND).await;
    assert_eq!(
        began.elapsed(),
        5 * SECOND,
        "the native step's own 5 s stop bound ends the drain, as in drain()"
    );
    assert!(warnings.outlived().is_empty(), "no task outlived the bound");
    assert_eq!(
        native.dropped().len(),
        1,
        "the running native step was stopped"
    );
}

#[tokio::test(start_paused = true)]
async fn outlived_warn_names_each_task_still_running() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let (warnings, _guard) = capture();
    let stuck = ProbeNative::new("stuck-step", Duration::from_secs(86_400));
    let quick = ProbeNative::new("quick-step", SECOND);
    let registry = Arc::new(Registry::new(vec![
        native_group("ticker", "stuck-step", 10 * SECOND),
        native_group("sprinter", "quick-step", 10 * SECOND),
    ]));
    let _ = registry.bind_native("stuck-step", Arc::new(stuck.clone()));
    let _ = registry.bind_native("quick-step", Arc::new(quick.clone()));
    let handle = driver(&registry);
    sleep(10 * MS).await;
    assert_eq!(stuck.run_count(), 1, "the stuck step is running");
    assert_eq!(quick.run_count(), 1, "the quick step is running");

    handle.drain_by(Instant::now() + 3 * SECOND).await;
    assert_eq!(
        quick.ended().len(),
        1,
        "the quick step finished inside the bound"
    );
    let outlived = warnings.outlived();
    assert_eq!(outlived.len(), 1, "one warn line: {outlived:?}");
    let pending = outlived[0].pending.as_deref().unwrap_or_default();
    assert!(
        pending.contains("ticker"),
        "the stuck task is named: {pending}"
    );
    assert!(
        !pending.contains("sprinter"),
        "a task that already ended is not named: {pending}"
    );
}

#[tokio::test(start_paused = true)]
async fn outlived_warn_omits_a_group_that_ended_behind_a_stuck_native() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let (warnings, _guard) = capture();
    let stuck = ProbeNative::new("stuck-step", Duration::from_secs(86_400));
    let registry = Arc::new(Registry::new(vec![
        native_group("ticker", "stuck-step", 10 * SECOND),
        group("alpha", vec![python("a")]),
    ]));
    let _ = registry.bind_native("stuck-step", Arc::new(stuck.clone()));
    // Alpha's first run is far off, so its task ends as soon as the drain tells it.
    let worker = FakeWorker::scheduling(&[("alpha", 100_000, &["python"])]);
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(SECOND).await;
    assert_eq!(stuck.run_count(), 1, "the stuck step is running");
    let status = registry.statuses().group("alpha").cloned();
    assert_eq!(
        status.map(|status| status.enabled),
        Some(true),
        "alpha is admitted and waiting for its first run"
    );

    handle.drain_by(Instant::now() + 3 * SECOND).await;
    let outlived = warnings.outlived();
    assert_eq!(outlived.len(), 1, "one warn line: {outlived:?}");
    let pending = outlived[0].pending.as_deref().unwrap_or_default();
    assert!(
        pending.contains("ticker"),
        "the stuck native is named: {pending}"
    );
    assert!(
        !pending.contains("alpha"),
        "an op group that ended while the native join waited is not named: {pending}"
    );
}

#[tokio::test(start_paused = true)]
async fn drain_by_fences_the_lease_before_its_first_poll() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let ticker = ProbeNative::new("tick-step", Duration::ZERO);
    let registry = Arc::new(Registry::new(vec![
        native_group("ticker", "tick-step", 10 * SECOND),
        group("alpha", vec![python("a")]),
    ]));
    let _ = registry.bind_native("tick-step", Arc::new(ticker.clone()));
    let worker = FakeWorker::scheduling(&[("alpha", 5_000, &["python"])]);
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(SECOND).await;
    assert_eq!(ticker.run_count(), 1, "the native step ran at startup");

    // W0: the call fences the lease; its future is not polled until well past both starts.
    let drain = handle.drain_by(Instant::now() + 30 * SECOND);
    sleep(20 * SECOND).await;
    assert!(
        worker.starts("alpha").is_empty(),
        "no op group starts after the call, before its first poll"
    );
    assert_eq!(ticker.run_count(), 1, "no native run after the call");
    drain.await;
}

#[tokio::test(start_paused = true)]
async fn drain_by_fences_an_admission_still_pending_at_the_call() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![group("alpha", vec![python("a")])]));
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python"])]);
    let handle = driver(&registry);
    // The attach is still queued on the command loop when the call fences the lease.
    attach(&handle, GENERATION, &worker);
    let drain = handle.drain_by(Instant::now() + 30 * SECOND);
    sleep(20 * SECOND).await;
    assert!(
        worker.frames().is_empty(),
        "an attach still queued at the call sends no frame, not even periodic.schedule: {:?}",
        worker.frames()
    );
    assert_eq!(
        registry.generation(),
        None,
        "an attach still queued at the call never becomes the registry's generation"
    );
    let status = registry.statuses().group("alpha").cloned();
    assert_eq!(
        status.map(|status| status.enabled),
        Some(false),
        "an attach still queued at the call enables no op group"
    );
    drain.await;
}

#[tokio::test(start_paused = true)]
async fn drain_by_ends_an_admission_in_flight_at_the_call() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![group("alpha", vec![python("a")])]));
    let worker = FakeWorker::sealed();
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(SECOND).await;
    assert_eq!(
        worker.frames().len(),
        1,
        "admission sent periodic.schedule and waits on it"
    );

    // W0: the admission task ends at its next poll, before the drain's future is polled.
    let drain = handle.drain_by(Instant::now() + 30 * SECOND);
    sleep(SECOND).await;
    assert!(
        worker.schedule_dropped.load(Ordering::SeqCst),
        "the call ended the admission task that was waiting"
    );
    assert_eq!(worker.frames().len(), 1, "no frame after the call");
    drain.await;
}
