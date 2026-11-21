//! The startup-progress state behind `GET /api/admin/startup-progress`.
//!
//! One state exists per process, reached through [`shared`]. Process records (the hub step and
//! hook-recorded steps) persist for the process; spawn records (worker-phase errors), `done` and
//! `install_dir` reset at each worker spawn through [`StartupProgress::begin_spawn`].
//!
//! The body carries public text only: a name outside [`PUBLIC_STEP_NAMES`] is shown as
//! [`UNNAMED_STEP`], and an error entry's text is always [`HOOK_STEP_FAILED`] or
//! [`WORKER_PHASE_FAILED`]. Every other detail goes to the daemon log.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gobby_core::family::StartupRecorder;

/// The only step and subsystem names the body may carry. A family that needs a name on the row
/// adds it here in its own commit, where it is reviewed.
pub const PUBLIC_STEP_NAMES: &[&str] = &[
    "PostgreSQL hub initialized",
    "storage_and_config",
    "content_refusal",
    "startup_content",
    "config_runtime",
    "runtime_services",
];

/// The name shown for any step or subsystem outside [`PUBLIC_STEP_NAMES`].
pub const UNNAMED_STEP: &str = "unnamed step";

/// The error text of a step a start hook recorded as failed.
pub const HOOK_STEP_FAILED: &str = "failed; see the daemon log";

/// The error text of a worker phase that failed.
pub const WORKER_PHASE_FAILED: &str = "worker phase failed; see the daemon log";

static SHARED: LazyLock<Arc<StartupProgress>> = LazyLock::new(|| Arc::new(StartupProgress::new()));

/// The process's one startup-progress state.
pub fn shared() -> &'static Arc<StartupProgress> {
    &SHARED
}

/// The steps, errors and flags the startup-progress row reports.
#[derive(Default)]
pub struct StartupProgress {
    _unimplemented: (),
}

impl StartupProgress {
    /// A state whose elapsed time counts from now on the monotonic clock.
    pub fn new() -> Self {
        Self::default()
    }

    /// A state whose elapsed time is what `clock` returns.
    pub fn with_clock(_clock: impl Fn() -> Duration + Send + Sync + 'static) -> Self {
        Self::default()
    }

    /// Clears the spawn records, sets `done` false and clears `install_dir`.
    pub fn begin_spawn(&self) {}

    /// Marks the start done.
    pub fn finish(&self) {}

    /// Marks restart recovery ready.
    pub fn mark_recovery_ready(&self) {}

    /// Marks restart recovery pending again.
    pub fn mark_recovery_pending(&self) {}

    /// Holds the worker-reported install directory, which the body never carries.
    pub fn set_install_dir(&self, _dir: &str) {}

    /// The install directory the first phase reported, if any.
    pub fn install_dir(&self) -> Option<String> {
        None
    }

    /// Records the hub step as completed.
    pub fn record_hub_step(&self) {}

    /// Records that the worker phase `phase` failed.
    pub fn record_phase_failed(&self, _phase: &'static str) {}

    /// The compact JSON body of the startup-progress row.
    pub fn body(&self) -> Vec<u8> {
        b"{}".to_vec()
    }
}

impl StartupRecorder for StartupProgress {
    fn record_step(&self, _family: &str, _step: &str, _outcome: &str) {}
}

#[cfg(test)]
mod tests;
