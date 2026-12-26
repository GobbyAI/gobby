//! One job run: a single-instance slot, a cooperative deadline under the job's Python
//! timeout name, the driver's stop, and a join that turns a panic into that job's failure.
//! Replaces the timeouts Python passed to each `gcode` subprocess (for example
//! src/gobby/code_index/maintenance.py:121-184 and nightly_repair.py:137-150) and its
//! `_running` guard (nightly_repair.py:94-101), under coordinator ruling 06425582: the work
//! runs in process, so the timeout is a cooperative deadline under the same setting name.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gobby_core::child::CancelSignal;
use gobby_core::periodic::{NativeOutcome, NativeStop};
use tokio::sync::oneshot;

/// A job's name and the Python setting its timeout comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobSpec {
    pub name: &'static str,
    pub timeout_key: &'static str,
}

/// Admits one run of a job at a time.
#[derive(Debug, Clone, Default)]
pub struct JobSlot(Arc<AtomicBool>);

/// Holds a job's slot; the slot frees when the guard drops.
#[derive(Debug)]
pub struct JobGuard(Arc<AtomicBool>);

impl JobSlot {
    /// Take the slot, or `None` while another run holds it.
    pub fn try_begin(&self) -> Option<JobGuard> {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| JobGuard(Arc::clone(&self.0)))
    }

    /// Whether a run holds the slot.
    pub fn is_busy(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Why a job stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupted {
    /// The job's deadline passed.
    Deadline,
    /// The driver asked the job to stop.
    Stopped,
}

/// What a job's work returns instead of a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobError {
    Interrupted(Interrupted),
    Failed(String),
}

impl From<Interrupted> for JobError {
    fn from(interrupted: Interrupted) -> Self {
        Self::Interrupted(interrupted)
    }
}

/// A run's deadline and stop flag, which the work checks between its steps.
#[derive(Clone)]
pub struct JobCtx {
    deadline: Instant,
    cancel: CancelSignal,
    before_child: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for JobCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobCtx")
            .field("deadline", &self.deadline)
            .field("cancelled", &self.cancel.is_cancelled())
            .finish()
    }
}

// The blocking pass and its scoped file workers each own a fresh thread.
// Projector and reindexer traits also serve standalone callers, so bind the
// pass signal here without changing those callers' signatures.
thread_local! {
    static WORKER: std::cell::OnceCell<JobCtx> = const { std::cell::OnceCell::new() };
}

pub(super) fn worker_stop() -> CancelSignal {
    WORKER.with(|worker| {
        worker
            .get()
            .map(|ctx| ctx.cancel.clone())
            .unwrap_or_default()
    })
}

pub(super) fn admit_child() -> bool {
    WORKER.with(|worker| {
        worker.get().is_none_or(|ctx| {
            ctx.checkpoint().is_ok() && ctx.before_child.as_ref().is_none_or(|check| check())
        })
    })
}

impl JobCtx {
    pub(super) fn bind_worker(&self) {
        WORKER.with(|worker| {
            assert!(worker.set(self.clone()).is_ok(), "worker already bound");
        });
    }

    pub(super) fn with_child_admission(
        mut self,
        check: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.before_child = Some(Arc::new(check));
        self
    }

    /// A context whose deadline is `timeout` from now.
    pub fn new(timeout: Duration) -> Self {
        Self {
            deadline: deadline_after(timeout),
            cancel: CancelSignal::new(),
            before_child: None,
        }
    }

    /// `Err` once the run is stopped or its deadline has passed; a stop wins.
    pub fn checkpoint(&self) -> Result<(), Interrupted> {
        if self.cancel.is_cancelled() {
            return Err(Interrupted::Stopped);
        }
        if Instant::now() >= self.deadline {
            return Err(Interrupted::Deadline);
        }
        Ok(())
    }

    /// A child for one step: its deadline is the sooner of `timeout` from now and this
    /// context's, and it shares this context's stop.
    pub fn step(&self, timeout: Duration) -> JobCtx {
        JobCtx {
            deadline: deadline_after(timeout).min(self.deadline),
            cancel: self.cancel.clone(),
            before_child: self.before_child.clone(),
        }
    }

    /// The time left before the deadline, zero once it has passed.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Ask the run to stop at its next checkpoint.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

/// `timeout` from now; a timeout past what `Instant` can hold waits about a century.
fn deadline_after(timeout: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(timeout)
        .or_else(|| now.checked_add(Duration::from_secs(100 * 365 * 24 * 3600)))
        .unwrap_or(now)
}

/// How one run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome<T> {
    Completed(T),
    /// Another run held the slot, so this one did not start.
    AlreadyRunning,
    /// The run passed the deadline its timeout set; the timeout is reported with it.
    DeadlineExceeded(Duration),
    Stopped,
    Panicked,
    Failed(String),
}

impl<T> JobOutcome<T> {
    /// The periodic driver's view of this run of `spec`; `count` is reported for a
    /// completed run. A slot held by another run is a skip, not a failure.
    pub fn native(&self, spec: &JobSpec, count: Option<u64>) -> NativeOutcome {
        let failed = |error: String| NativeOutcome {
            ok: false,
            error: Some(error),
            next_delay: None,
            count: None,
        };
        match self {
            Self::Completed(_) => NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count,
            },
            Self::AlreadyRunning => NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            },
            Self::DeadlineExceeded(timeout) => failed(format!(
                "{} exceeded its {} deadline of {}s",
                spec.name,
                spec.timeout_key,
                timeout.as_secs_f64()
            )),
            Self::Stopped => failed(format!("{} stopped", spec.name)),
            Self::Panicked => failed(format!("{} panicked", spec.name)),
            Self::Failed(error) => failed(error.clone()),
        }
    }

    fn from_result(result: Result<T, JobError>, timeout: Duration) -> Self {
        match result {
            Ok(value) => Self::Completed(value),
            Err(JobError::Interrupted(Interrupted::Deadline)) => Self::DeadlineExceeded(timeout),
            Err(JobError::Interrupted(Interrupted::Stopped)) => Self::Stopped,
            Err(JobError::Failed(error)) => Self::Failed(error),
        }
    }
}

/// Run blocking work on its own thread, named for the job, under the job's slot, its
/// deadline and the driver's stop. Returns at the deadline or the stop without waiting
/// for work that ignores them; the slot stays held until that work ends.
pub async fn run_blocking<T, F>(
    spec: &JobSpec,
    slot: &JobSlot,
    timeout: Duration,
    stop: NativeStop,
    work: F,
) -> JobOutcome<T>
where
    T: Send + 'static,
    F: FnOnce(&JobCtx) -> Result<T, JobError> + Send + 'static,
{
    run_blocking_with(spec, slot, timeout, JobCtx::new(timeout), stop, work).await
}

pub(super) async fn run_blocking_with<T, F>(
    spec: &JobSpec,
    slot: &JobSlot,
    timeout: Duration,
    ctx: JobCtx,
    mut stop: NativeStop,
    work: F,
) -> JobOutcome<T>
where
    T: Send + 'static,
    F: FnOnce(&JobCtx) -> Result<T, JobError> + Send + 'static,
{
    let Some(guard) = slot.try_begin() else {
        return JobOutcome::AlreadyRunning;
    };
    let work_ctx = ctx.clone();
    let (sender, mut receiver) = oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name(spec.name.to_string())
        .spawn(move || {
            let _guard = guard;
            work_ctx.bind_worker();
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| work(&work_ctx)));
            let _ = sender.send(result);
        });
    let thread = match spawned {
        Ok(thread) => thread,
        Err(error) => {
            return JobOutcome::Failed(format!(
                "{} could not start its thread: {error}",
                spec.name
            ));
        }
    };
    struct CancelOnDrop<'a>(&'a JobCtx);
    impl Drop for CancelOnDrop<'_> {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let _cancel = CancelOnDrop(&ctx);
    tokio::select! {
        biased;
        () = stop.stopped() => {
            ctx.cancel();
            let _ = receiver.await;
            let _ = thread.join();
            JobOutcome::Stopped
        }
        joined = &mut receiver => {
            let _ = thread.join();
            match joined {
                Ok(Ok(result)) => JobOutcome::from_result(result, timeout),
                Ok(Err(_)) | Err(_) => JobOutcome::Panicked,
            }
        },
        () = tokio::time::sleep_until(ctx.deadline.into()) => {
            ctx.cancel();
            JobOutcome::DeadlineExceeded(timeout)
        }
    }
}

/// Run async work as its own task under the job's slot, its deadline and the driver's
/// stop. The work is dropped at the deadline or the stop, as Python's `wait_for` cancels.
pub async fn run_async<T, F, Fut>(
    _spec: &JobSpec,
    slot: &JobSlot,
    timeout: Duration,
    mut stop: NativeStop,
    work: F,
) -> JobOutcome<T>
where
    T: Send + 'static,
    F: FnOnce(JobCtx) -> Fut,
    Fut: Future<Output = Result<T, JobError>> + Send + 'static,
{
    let Some(guard) = slot.try_begin() else {
        return JobOutcome::AlreadyRunning;
    };
    let ctx = JobCtx::new(timeout);
    let future = work(ctx.clone());
    let mut handle = tokio::spawn(async move {
        let _guard = guard;
        future.await
    });
    tokio::select! {
        biased;
        joined = &mut handle => match joined {
            Ok(result) => JobOutcome::from_result(result, timeout),
            Err(error) if error.is_panic() => JobOutcome::Panicked,
            Err(_) => JobOutcome::Stopped,
        },
        () = stop.stopped() => {
            ctx.cancel();
            handle.abort();
            JobOutcome::Stopped
        }
        () = tokio::time::sleep_until(ctx.deadline.into()) => {
            ctx.cancel();
            handle.abort();
            JobOutcome::DeadlineExceeded(timeout)
        }
    }
}
