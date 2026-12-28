//! The capability job uses the worker row's daily cadence after native selection.

use super::*;

struct StartTimes(tokio::sync::mpsc::UnboundedSender<Instant>);

impl NativeStep for StartTimes {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        self.0.send(Instant::now()).unwrap();
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn capability_refresh_runs_immediately_and_daily_without_worker_calls() {
    const STEP: &str = "provider-capability-refresh";
    let row = steps::groups()
        .into_iter()
        .find(|row| row.group == STEP)
        .expect("the worker advertises capability refresh");
    let day = Duration::from_secs(24 * 60 * 60);
    assert_eq!(row.cadence.first_run, Duration::ZERO);
    assert_eq!(row.cadence.next, day);
    let registry = Arc::new(Registry::new(vec![row]));
    let (starts, mut times) = tokio::sync::mpsc::unbounded_channel();
    registry
        .bind_native(STEP, Arc::new(StartTimes(starts)))
        .expect("bind capability refresh");
    let worker = FakeWorker::scheduling(&[(STEP, 0, &["native:provider-capability-refresh"])]);
    let handle = driver(&registry);
    let admitted_at = Instant::now();
    attach(&handle, GENERATION, &worker);
    let first = tokio::time::timeout(SECOND, times.recv()).await.unwrap();
    let second = tokio::time::timeout(day + SECOND, times.recv())
        .await
        .unwrap();
    handle.drain().await;
    assert_eq!(first, Some(admitted_at));
    assert_eq!(second, Some(admitted_at + day));
    assert!(times.try_recv().is_err());
    assert!(worker.starts(STEP).is_empty());
}
