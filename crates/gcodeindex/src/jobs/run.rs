//! One job run: a single-instance slot, a cooperative deadline under the job's Python
//! timeout name, the driver's stop, and a join that turns a panic into that job's failure.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use gobby_core::periodic::{NativeOutcome, NativeStop};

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
        None
    }

    /// Whether a run holds the slot.
    pub fn is_busy(&self) -> bool {
        false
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
#[derive(Debug, Clone)]
pub struct JobCtx {
    deadline: Instant,
    cancel: Arc<AtomicBool>,
}

impl JobCtx {
    /// A context whose deadline is `timeout` from now.
    pub fn new(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            cancel: Arc::default(),
        }
    }

    /// `Err` once the run is stopped or its deadline has passed; a stop wins.
    pub fn checkpoint(&self) -> Result<(), Interrupted> {
        Ok(())
    }

    /// A child for one step: its deadline is the sooner of `timeout` from now and this
    /// context's, and it shares this context's stop.
    pub fn step(&self, _timeout: Duration) -> JobCtx {
        self.clone()
    }

    /// The time left before the deadline, zero once it has passed.
    pub fn remaining(&self) -> Duration {
        Duration::ZERO
    }

    /// Ask the run to stop at its next checkpoint.
    pub fn cancel(&self) {}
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
    pub fn native(&self, _spec: &JobSpec, _count: Option<u64>) -> NativeOutcome {
        NativeOutcome {
            ok: false,
            error: None,
            next_delay: None,
            count: None,
        }
    }
}

/// Run blocking work on its own thread, named for the job, under the job's slot, its
/// deadline and the driver's stop. Returns at the deadline or the stop without waiting
/// for work that ignores them; the slot stays held until that work ends.
pub async fn run_blocking<T, F>(
    _spec: &JobSpec,
    _slot: &JobSlot,
    _timeout: Duration,
    _stop: NativeStop,
    _work: F,
) -> JobOutcome<T>
where
    T: Send + 'static,
    F: FnOnce(&JobCtx) -> Result<T, JobError> + Send + 'static,
{
    JobOutcome::Failed("job runner is not built".to_string())
}

/// Run async work as its own task under the job's slot, its deadline and the driver's
/// stop. The work is dropped at the deadline or the stop, as Python's `wait_for` cancels.
pub async fn run_async<T, F, Fut>(
    _spec: &JobSpec,
    _slot: &JobSlot,
    _timeout: Duration,
    _stop: NativeStop,
    _work: F,
) -> JobOutcome<T>
where
    T: Send + 'static,
    F: FnOnce(JobCtx) -> Fut,
    Fut: Future<Output = Result<T, JobError>> + Send + 'static,
{
    JobOutcome::Failed("job runner is not built".to_string())
}
