//! The capability job uses the worker row's daily cadence after native selection.

use super::*;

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
    let probe = ProbeNative::new(STEP, SECOND);
    registry
        .bind_native(STEP, Arc::new(probe.clone()))
        .expect("bind capability refresh");
    let worker = FakeWorker::scheduling(&[(STEP, 0, &["native:provider-capability-refresh"])]);
    let handle = driver(&registry);
    let admitted_at = Instant::now();
    attach(&handle, GENERATION, &worker);
    // The paused clock advances only when the driver and probe are idle.
    sleep(4 * SECOND).await;
    assert_eq!(probe.began(), [admitted_at]);
    let finished = probe.ended()[0];
    sleep(day).await;
    handle.drain().await;
    assert_eq!(probe.began(), [admitted_at, finished + day]);
    assert!(worker.starts(STEP).is_empty());
}
