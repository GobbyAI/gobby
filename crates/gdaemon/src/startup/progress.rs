//! The startup-progress state behind `GET /api/admin/startup-progress`.
//!
//! One state exists per process, reached through [`shared`]. Process records (the hub step and
//! hook-recorded steps) persist for the process; spawn records (worker-phase errors and
//! recovery records), `done` and `install_dir` reset at each worker spawn through
//! [`StartupProgress::begin_spawn`].
//!
//! The body carries public text only: a name outside [`PUBLIC_STEP_NAMES`] is shown as
//! [`UNNAMED_STEP`], and an error entry's text is always [`HOOK_STEP_FAILED`] or
//! [`WORKER_PHASE_FAILED`]. Every other detail goes to the daemon log.

use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gobby_core::family::StartupRecorder;
use gobby_core::startup_step::StepOutcome;
use serde::Serialize;

/// The only step and subsystem names the body may carry. A family that needs a name on the row
/// adds it here in its own commit, where it is reviewed.
pub const PUBLIC_STEP_NAMES: &[&str] = &[
    "PostgreSQL hub initialized",
    "storage_and_config",
    "content_refusal",
    "startup_content",
    "config_runtime",
    "runtime_services",
    "Agent lifecycle monitor",
    "Pipeline recovery",
    // The subsystem ids a worker start reply may report (lifecycle::services).
    "mcp_servers",
    "embeddings",
    "terminal_host",
    "code_index_bm25",
    "code_index_tasks",
    "ui_development_server",
    "communications",
];

/// The name shown for any step or subsystem outside [`PUBLIC_STEP_NAMES`].
pub const UNNAMED_STEP: &str = "unnamed step";

/// The error text of a step a start hook recorded as failed.
pub const HOOK_STEP_FAILED: &str = "failed; see the daemon log";

/// The error text of a worker phase that failed.
pub const WORKER_PHASE_FAILED: &str = "worker phase failed; see the daemon log";

/// The hub step's name, the first entry of [`PUBLIC_STEP_NAMES`].
const HUB_STEP: &str = "PostgreSQL hub initialized";

const LOG_TARGET: &str = "gobby.lifecycle";

static SHARED: LazyLock<Arc<StartupProgress>> = LazyLock::new(|| Arc::new(StartupProgress::new()));

/// The process's one startup-progress state.
pub fn shared() -> &'static Arc<StartupProgress> {
    &SHARED
}

/// The name the body shows for `name`: the matching public name, or [`UNNAMED_STEP`]. A name
/// outside the set is logged at warn and never serialized; [`UNNAMED_STEP`] itself is kept
/// without a log line.
fn public_name(name: &str) -> &'static str {
    match PUBLIC_STEP_NAMES.iter().find(|public| **public == name) {
        Some(public) => public,
        None if name == UNNAMED_STEP => UNNAMED_STEP,
        None => {
            tracing::warn!(
                target: LOG_TARGET,
                "startup step name {name} is not public; the row shows {UNNAMED_STEP}"
            );
            UNNAMED_STEP
        }
    }
}

/// One error entry, in Python's key order.
#[derive(Clone, Copy, Serialize)]
struct ErrorEntry {
    subsystem: &'static str,
    error: &'static str,
}

/// The body, with Python's keys in Python's order.
#[derive(Serialize)]
struct Body<'a> {
    steps_completed: Vec<&'static str>,
    steps_scheduled: &'a [&'static str],
    errors: Vec<ErrorEntry>,
    done: bool,
    elapsed_seconds: f64,
    restart_recovery_pending: bool,
}

#[derive(Default)]
struct Records {
    /// Process records: the hub step and hook-recorded completions.
    completed: Vec<&'static str>,
    /// Process records: hook-recorded scheduled steps.
    scheduled: Vec<&'static str>,
    /// Process records: hook-recorded failures.
    hook_errors: Vec<ErrorEntry>,
    /// Spawn records: worker-phase failures.
    phase_errors: Vec<ErrorEntry>,
    /// Spawn records: recovery steps the worker's order reported as completed.
    recovery_completed: Vec<&'static str>,
    /// Spawn records: recovery steps the worker's order reported as failed.
    recovery_errors: Vec<ErrorEntry>,
    done: bool,
    recovery_ready: bool,
    install_dir: Option<String>,
}

type Clock = Box<dyn Fn() -> Duration + Send + Sync>;

/// The steps, errors and flags the startup-progress row reports.
pub struct StartupProgress {
    clock: Clock,
    records: Mutex<Records>,
}

impl Default for StartupProgress {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
pub(crate) struct HealthSnapshot {
    pub done: bool,
    pub recovery_ready: bool,
    pub install_dir: Option<String>,
}

impl StartupProgress {
    /// A state whose elapsed time counts from now on the monotonic clock.
    pub fn new() -> Self {
        let started = Instant::now();
        Self::with_clock(move || started.elapsed())
    }

    /// A state whose elapsed time is what `clock` returns.
    pub fn with_clock(clock: impl Fn() -> Duration + Send + Sync + 'static) -> Self {
        Self {
            clock: Box::new(clock),
            records: Mutex::new(Records::default()),
        }
    }

    fn records(&self) -> MutexGuard<'_, Records> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Clears the spawn records, sets `done` false and clears `install_dir`.
    pub fn begin_spawn(&self) {
        let mut records = self.records();
        records.phase_errors.clear();
        records.recovery_completed.clear();
        records.recovery_errors.clear();
        records.done = false;
        records.install_dir = None;
    }

    /// Marks the start done.
    pub fn finish(&self) {
        self.records().done = true;
    }

    /// Marks restart recovery ready.
    pub fn mark_recovery_ready(&self) {
        self.records().recovery_ready = true;
    }

    /// Marks restart recovery pending again.
    pub fn mark_recovery_pending(&self) {
        self.records().recovery_ready = false;
    }

    /// Holds the worker-reported install directory, which the body never carries.
    pub fn set_install_dir(&self, dir: &str) {
        self.records().install_dir = Some(dir.to_owned());
    }

    /// The install directory the first phase reported, if any.
    pub fn install_dir(&self) -> Option<String> {
        self.records().install_dir.clone()
    }

    /// Read the public health facts without waiting for a startup writer.
    pub(crate) fn health_snapshot(&self) -> HealthSnapshot {
        let Ok(records) = self.records.try_lock() else {
            return HealthSnapshot::default();
        };
        HealthSnapshot {
            done: records.done,
            recovery_ready: records.recovery_ready,
            install_dir: records.install_dir.clone(),
        }
    }

    /// Records the hub step as completed.
    pub fn record_hub_step(&self) {
        self.records().completed.push(HUB_STEP);
    }

    /// Records that the worker phase `phase` failed. The worker's message and error type are the
    /// caller's to log; the entry carries only the phase name and the fixed text.
    pub fn record_phase_failed(&self, phase: &'static str) {
        let entry = ErrorEntry {
            subsystem: public_name(phase),
            error: WORKER_PHASE_FAILED,
        };
        self.records().phase_errors.push(entry);
    }

    /// Records a recovery step the worker's order reported, with `outcome`, as a spawn record.
    /// A failed step carries only [`HOOK_STEP_FAILED`]. Recovery records no scheduled step, so
    /// one is logged and not recorded.
    pub fn record_recovery_step(&self, name: &'static str, outcome: StepOutcome) {
        tracing::debug!(target: LOG_TARGET, "startup step {name} recorded by recovery");
        let name = public_name(name);
        match outcome {
            StepOutcome::Completed => self.records().recovery_completed.push(name),
            StepOutcome::Failed => {
                let entry = ErrorEntry {
                    subsystem: name,
                    error: HOOK_STEP_FAILED,
                };
                self.records().recovery_errors.push(entry);
            }
            StepOutcome::Scheduled => tracing::warn!(
                target: LOG_TARGET,
                "recovery step {name} was reported as scheduled; recovery records only \
                 completed and failed steps"
            ),
        }
    }

    /// The compact JSON body of the startup-progress row.
    pub fn body(&self) -> Vec<u8> {
        let elapsed = elapsed_seconds((self.clock)());
        let records = self.records();
        let body = Body {
            steps_completed: records
                .completed
                .iter()
                .chain(&records.recovery_completed)
                .copied()
                .collect(),
            steps_scheduled: &records.scheduled,
            errors: records
                .hook_errors
                .iter()
                .chain(&records.phase_errors)
                .chain(&records.recovery_errors)
                .copied()
                .collect(),
            done: records.done,
            elapsed_seconds: elapsed,
            restart_recovery_pending: !records.recovery_ready,
        };
        // Every field is a string, a bool or a finite f64, so serialization cannot fail.
        serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec())
    }
}

/// `elapsed` in seconds rounded to one decimal half to even on the exact value, as Python's
/// `round(x, 1)` rounds.
fn elapsed_seconds(elapsed: Duration) -> f64 {
    format!("{:.1}", elapsed.as_secs_f64())
        .parse()
        .unwrap_or_default()
}

impl StartupRecorder for StartupProgress {
    fn record_step(&self, family: &str, step: &str, outcome: &str) {
        tracing::debug!(target: LOG_TARGET, "startup step {step} recorded by {family}");
        let name = public_name(step);
        match outcome {
            "completed" => self.records().completed.push(name),
            "scheduled" => self.records().scheduled.push(name),
            _ => {
                tracing::warn!(
                    target: LOG_TARGET,
                    "startup step {family}/{step} failed: {outcome}"
                );
                let entry = ErrorEntry {
                    subsystem: name,
                    error: HOOK_STEP_FAILED,
                };
                self.records().hook_errors.push(entry);
            }
        }
    }
}

#[cfg(test)]
mod tests;
