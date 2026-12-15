//! Completed ticks and native step counts in registry status.

use std::sync::atomic::AtomicUsize;

use super::*;

#[derive(Default)]
struct SuccessFailureTimeout(AtomicUsize);

impl NativeStep for SuccessFailureTimeout {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let tick = self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if tick == 2 {
                std::future::pending::<()>().await;
            }
            NativeOutcome {
                ok: tick == 0,
                error: (tick != 0).then(|| "scripted failure".to_owned()),
                next_delay: None,
                count: None,
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn completed_ticks_record_success_failure_and_timeout() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![GroupSpec {
        iteration_timeout: Some(5 * SECOND),
        ..lease_group("alpha", "step", 10 * SECOND)
    }]));
    registry
        .bind_native("step", Arc::new(SuccessFailureTimeout::default()))
        .expect("bind scripted step");
    let handle = driver(&registry);
    sleep(SECOND).await;
    let first = registry.statuses().group("alpha").expect("group").clone();
    assert!(first.last_result.as_ref().expect("success result").ok);
    assert_eq!(first.tick_count, 1);
    assert!(first.last_tick_at.is_some());
    assert_eq!(first.last_success_at, first.last_tick_at);

    sleep(10 * SECOND).await;
    let second = registry.statuses().group("alpha").expect("group").clone();
    assert_eq!(second.tick_count, 2);
    // UTC timestamps have wall-clock resolution even while Tokio time is paused.
    assert!(second.last_tick_at.is_some());
    assert!(second.last_tick_at >= first.last_tick_at);
    assert_eq!(second.last_success_at, first.last_success_at);
    let failure = second.last_result.expect("failure result");
    assert!(!failure.ok);
    assert!(!failure.timed_out);
    assert_eq!(failure.error.as_deref(), Some("scripted failure"));

    sleep(15 * SECOND).await;
    let third = registry.statuses().group("alpha").expect("group").clone();
    assert_eq!(third.tick_count, 3);
    assert!(third.last_tick_at.is_some());
    assert!(third.last_tick_at >= second.last_tick_at);
    assert_eq!(third.last_success_at, first.last_success_at);
    let timeout = third.last_result.expect("timeout result");
    assert!(!timeout.ok);
    assert!(timeout.timed_out);
    assert_eq!(
        timeout.error.as_deref(),
        Some("the native step ran past the iteration deadline")
    );
    handle.drain().await;
}

struct Counted;

impl NativeStep for Counted {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: Some(3),
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn last_result_counts_only_native_steps_with_counts() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![group(
        "alpha",
        vec![
            native("counted", true),
            native("uncounted", true),
            python("a3"),
        ],
    )]));
    registry
        .bind_native("counted", Arc::new(Counted))
        .expect("bind counted step");
    registry
        .bind_native("uncounted", Arc::new(ProbeNative::new("uncounted", SECOND)))
        .expect("bind uncounted step");
    let worker = FakeWorker::scheduling(&[(
        "alpha",
        0,
        &["native:counted", "native:uncounted", "python"],
    )]);
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(30 * SECOND).await;
    let result = last_result(&registry, "alpha").expect("completed iteration");
    assert!(result.ok);
    assert_eq!(worker.starts("alpha").len(), 1, "the Python segment ran");
    assert_eq!(result.counts, BTreeMap::from([("counted".to_owned(), 3)]));
    handle.drain().await;
}
