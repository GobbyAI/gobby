//! The code-index job runner: one run per slot, a cooperative deadline under the job's
//! Python timeout name, the driver's stop, and a panic that fails only its own run.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gobby_codeindex::jobs::{
    Interrupted, JobCtx, JobError, JobOutcome, JobSlot, JobSpec, run_async, run_blocking,
};
use gobby_core::periodic::{NativeOutcome, NativeStop};
use tokio::sync::watch;

const SPEC: JobSpec = JobSpec {
    name: "code-index-test-job",
    timeout_key: "code_index.test_timeout_seconds",
};
const LONG: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_millis(50);

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("build the test runtime")
}

fn quiet_stop() -> (watch::Sender<bool>, NativeStop) {
    let (sender, receiver) = watch::channel(false);
    (sender, NativeStop(receiver))
}

/// Wait up to five seconds for a run that outlived its join to give its slot back.
fn await_free(slot: &JobSlot) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while slot.is_busy() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    !slot.is_busy()
}

fn overrun() -> JobOutcome<()> {
    JobOutcome::DeadlineExceeded(SHORT)
}

#[test]
fn slot_admits_one_run_at_a_time() {
    let slot = JobSlot::default();

    let first = slot.try_begin();

    assert!(first.is_some());
    assert!(slot.is_busy());
    assert!(
        slot.clone().try_begin().is_none(),
        "a clone shares the slot"
    );
    drop(first);
    assert!(!slot.is_busy());
    assert!(slot.try_begin().is_some());
}

#[test]
fn checkpoint_reports_a_passed_deadline_and_prefers_a_stop() {
    let open = JobCtx::new(LONG);
    let expired = JobCtx::new(Duration::ZERO);

    assert_eq!(expired.checkpoint(), Err(Interrupted::Deadline));
    assert_eq!(open.checkpoint(), Ok(()));
    assert!(open.remaining() > LONG - Duration::from_secs(5));
    expired.cancel();
    assert_eq!(expired.checkpoint(), Err(Interrupted::Stopped));
}

#[test]
fn step_takes_the_sooner_deadline_and_shares_the_stop() {
    let parent = JobCtx::new(LONG);

    let expired_step = parent.step(Duration::ZERO);
    let long_step = parent.step(Duration::from_secs(3_600));

    assert_eq!(expired_step.checkpoint(), Err(Interrupted::Deadline));
    assert_eq!(parent.checkpoint(), Ok(()));
    let parent_left = parent.remaining();
    assert!(long_step.remaining() <= parent_left, "capped by the parent");
    assert!(long_step.remaining() > LONG - Duration::from_secs(5));
    parent.cancel();
    assert_eq!(long_step.checkpoint(), Err(Interrupted::Stopped));
}

#[test]
fn native_outcome_reports_counts_and_names_an_overrun() {
    let failed = |error: &str| NativeOutcome {
        ok: false,
        error: Some(error.to_string()),
        next_delay: None,
        count: None,
    };

    assert_eq!(
        JobOutcome::Completed(()).native(&SPEC, Some(3)),
        NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
            count: Some(3),
        }
    );
    assert_eq!(
        JobOutcome::<()>::AlreadyRunning.native(&SPEC, Some(3)),
        NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
            count: None,
        }
    );
    assert_eq!(
        JobOutcome::<()>::DeadlineExceeded(Duration::from_millis(1_500)).native(&SPEC, None),
        failed("code-index-test-job exceeded its code_index.test_timeout_seconds deadline of 1.5s")
    );
    assert_eq!(
        JobOutcome::<()>::Stopped.native(&SPEC, None),
        failed("code-index-test-job stopped")
    );
    assert_eq!(
        JobOutcome::<()>::Panicked.native(&SPEC, None),
        failed("code-index-test-job panicked")
    );
    assert_eq!(
        JobOutcome::<()>::Failed("boom".to_string()).native(&SPEC, None),
        failed("boom")
    );
}

#[test]
fn run_blocking_returns_the_value_from_a_thread_named_for_the_job() {
    let slot = JobSlot::default();
    let (_stop, stop) = quiet_stop();

    let outcome = runtime().block_on(run_blocking(&SPEC, &slot, LONG, stop, |_ctx| {
        Ok(std::thread::current().name().map(str::to_string))
    }));

    assert_eq!(
        outcome,
        JobOutcome::Completed(Some("code-index-test-job".to_string()))
    );
    assert!(await_free(&slot));
}

#[test]
fn run_blocking_does_not_start_while_the_slot_is_held() {
    let slot = JobSlot::default();
    let held = slot.try_begin().expect("the first run takes the slot");
    let started = Arc::new(AtomicBool::new(false));
    let ran = Arc::clone(&started);
    let (_stop, stop) = quiet_stop();

    let outcome = runtime().block_on(run_blocking(&SPEC, &slot, LONG, stop, move |_ctx| {
        ran.store(true, Ordering::SeqCst);
        Ok(())
    }));

    assert_eq!(outcome, JobOutcome::AlreadyRunning);
    assert!(!started.load(Ordering::SeqCst));
    drop(held);
}

#[test]
fn run_blocking_passes_a_work_failure_through() {
    let slot = JobSlot::default();
    let (_stop, stop) = quiet_stop();

    let outcome: JobOutcome<()> =
        runtime().block_on(run_blocking(&SPEC, &slot, LONG, stop, |_| {
            Err(JobError::Failed("boom".to_string()))
        }));

    assert_eq!(outcome, JobOutcome::Failed("boom".to_string()));
    assert!(await_free(&slot));
}

#[test]
fn run_blocking_fails_only_the_panicking_run_and_frees_the_slot() {
    let slot = JobSlot::default();
    let (_stop, stop) = quiet_stop();
    let rt = runtime();

    let outcome: JobOutcome<()> = rt.block_on(run_blocking(&SPEC, &slot, LONG, stop, |_| {
        panic!("the job's own bug")
    }));

    assert_eq!(outcome, JobOutcome::Panicked);
    assert!(await_free(&slot));
    let (_stop, stop) = quiet_stop();
    let next = rt.block_on(run_blocking(&SPEC, &slot, LONG, stop, |_| Ok(7)));
    assert_eq!(next, JobOutcome::Completed(7));
}

#[test]
fn run_blocking_reports_a_checkpoint_deadline_as_an_overrun() {
    // test-quality: allow SLEEP_IN_TEST -- the worker polls its real monotonic deadline, the behavior this test exercises.
    let slot = JobSlot::default();
    let (_stop, stop) = quiet_stop();

    let outcome = runtime().block_on(run_blocking(&SPEC, &slot, SHORT, stop, |ctx| {
        loop {
            ctx.checkpoint()?;
            std::thread::sleep(Duration::from_millis(5));
        }
    }));

    assert_eq!(outcome, overrun());
    assert!(await_free(&slot));
}

#[test]
fn run_blocking_returns_at_the_deadline_and_holds_the_slot_until_the_work_ends() {
    let slot = JobSlot::default();
    let (_stop, stop) = quiet_stop();
    let (release, released) = mpsc::channel::<()>();
    let began = Instant::now();

    let outcome = runtime().block_on(run_blocking(&SPEC, &slot, SHORT, stop, move |_ctx| {
        released
            .recv()
            .map_err(|error| JobError::Failed(error.to_string()))
    }));

    assert_eq!(outcome, overrun());
    assert!(began.elapsed() < Duration::from_secs(5));
    assert!(slot.is_busy(), "the overrunning work still holds the slot");
    assert!(slot.try_begin().is_none());
    release.send(()).expect("release the overrunning work");
    assert!(await_free(&slot));
}

#[test]
fn driver_stop_waits_for_the_worker_to_finish_cleanup() {
    let slot = JobSlot::default();
    let (stopper, stop) = quiet_stop();
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, released) = mpsc::channel();
    runtime().block_on(async {
        let run = run_blocking(&SPEC, &slot, LONG, stop, move |_| {
            started.send(()).expect("driver is listening");
            released
                .recv_timeout(Duration::from_secs(5))
                .map_err(|error| JobError::Failed(error.to_string()))
        });
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("worker returned before stop: {result:?}"),
            ready = running => ready.expect("worker started"),
        }
        stopper.send(true).expect("request stop");
        // Poll the stopped step once while the worker is still blocked. The ready
        // branch lets the test release it without a scheduling delay or a sleep.
        let returned_early = tokio::select! {
            biased;
            _ = &mut run => true,
            () = std::future::ready(()) => false,
        };
        release.send(()).expect("release worker");
        assert!(
            !returned_early,
            "driver returned while the worker was still running"
        );
        assert_eq!(run.await, JobOutcome::Stopped);
        assert!(
            !slot.is_busy(),
            "worker released its slot before the step returned"
        );
    });
}

#[test]
fn run_blocking_stops_when_the_driver_stops() {
    let slot = JobSlot::default();
    let (stopper, stop) = quiet_stop();
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, released) = mpsc::channel();
    let (observed, checkpoint) = tokio::sync::oneshot::channel();

    runtime().block_on(async {
        let run = run_blocking(&SPEC, &slot, LONG, stop, move |ctx| {
            started.send(()).expect("driver is listening");
            released
                .recv_timeout(Duration::from_secs(5))
                .expect("release worker");
            let result = ctx.checkpoint();
            observed
                .send(result)
                .expect("driver is checking cancellation");
            result.map_err(Into::into)
        });
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("worker returned before stop: {result:?}"),
            ready = running => ready.expect("worker started"),
        }
        stopper.send(true).expect("request stop");
        // Poll the driver to deliver cancellation while the worker is still held.
        let returned_early = tokio::select! {
            biased;
            _ = &mut run => true,
            () = std::future::ready(()) => false,
        };
        release.send(()).expect("release worker");
        assert!(!returned_early, "driver abandoned the worker");
        assert_eq!(run.await, JobOutcome::Stopped);
        assert_eq!(
            checkpoint.await.expect("worker checkpoint"),
            Err(Interrupted::Stopped)
        );
    });
}

#[test]
fn run_async_returns_the_value() {
    let slot = JobSlot::default();
    let (_stop, stop) = quiet_stop();

    let outcome = runtime().block_on(run_async(&SPEC, &slot, LONG, stop, |ctx| async move {
        ctx.checkpoint()?;
        Ok(5)
    }));

    assert_eq!(outcome, JobOutcome::Completed(5));
    assert!(!slot.is_busy());
}

#[test]
fn run_async_does_not_start_while_the_slot_is_held() {
    let slot = JobSlot::default();
    let held = slot.try_begin().expect("the first run takes the slot");
    let (_stop, stop) = quiet_stop();

    let outcome = runtime().block_on(run_async(&SPEC, &slot, LONG, stop, |_ctx| async { Ok(()) }));

    assert_eq!(outcome, JobOutcome::AlreadyRunning);
    drop(held);
}

#[test]
fn run_async_drops_the_work_at_the_deadline_and_frees_the_slot() {
    let slot = JobSlot::default();
    let (_stop, stop) = quiet_stop();
    let rt = runtime();

    let outcome = rt.block_on(run_async(&SPEC, &slot, SHORT, stop, |_ctx| {
        std::future::pending::<Result<(), JobError>>()
    }));

    assert_eq!(outcome, overrun());
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while slot.is_busy() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("aborted work releases its slot");
    });
}

#[test]
fn run_async_stops_when_the_driver_stops() {
    let slot = JobSlot::default();
    let (stopper, stop) = quiet_stop();
    let (started, running) = tokio::sync::oneshot::channel();

    let outcome = runtime().block_on(async {
        tokio::spawn(async move {
            running.await.expect("worker started");
            stopper.send(true).expect("request stop");
        });
        run_async(&SPEC, &slot, LONG, stop, |_ctx| async {
            started.send(()).expect("driver is listening");
            std::future::pending::<Result<(), JobError>>().await
        })
        .await
    });

    assert_eq!(outcome, JobOutcome::Stopped);
}

#[test]
fn run_async_fails_only_the_panicking_run() {
    let slot = JobSlot::default();
    let (_stop, stop) = quiet_stop();
    let rt = runtime();

    let outcome: JobOutcome<()> = rt.block_on(run_async(&SPEC, &slot, LONG, stop, |_| async {
        panic!("the job's own bug")
    }));

    assert_eq!(outcome, JobOutcome::Panicked);
    let (_stop, stop) = quiet_stop();
    let next = rt.block_on(run_async(&SPEC, &slot, LONG, stop, |_| async { Ok(7) }));
    assert_eq!(next, JobOutcome::Completed(7));
}
