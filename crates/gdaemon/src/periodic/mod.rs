//! Lease-scoped periodic work under the Rust runner.
//!
//! One driver per lease schedules every recurring Python job as one-iteration worker segments
//! through a [`driver::WorkerPort`], and runs the native steps bound in its [`Registry`] as its
//! own tasks. Nothing here starts unless the runner mode is [`RunnerMode::Rust`].

#[cfg(unix)]
pub(crate) mod acknowledged_stale_sweep;
mod admission;
pub(crate) mod agent_monitor;
pub use agent_monitor::idle_watchdog;
pub mod claim_sweep;
mod dispatch_mutex_refresh;
pub mod driver;
mod native_tasks;
pub mod natives;
pub(crate) mod owners;
mod parked_resume;
pub(crate) mod prompt_steps;
pub(crate) mod readiness;
pub mod registry;
pub(crate) mod run_endings;
pub(crate) mod run_lease;
pub mod run_recovery;
pub mod runtime_rotation;
pub mod steps;
pub(crate) mod stuck_steps;
pub mod sweep;
pub(crate) mod unhealthy_agents;

use std::sync::Arc;

use crate::lifecycle::worker_handshake::RunnerMode;

pub use driver::{
    Attachment, Delivered, DriverHandle, PeriodicRequest, PortError, PortFuture, WorkerPort,
};
pub use registry::{
    BindRefused, Cadence, GroupOrigin, GroupSpec, GroupStatus, LastResult, NativeFuture,
    NativeOutcome, NativeStep, NativeStop, Registry, SegmentSkew, SegmentSpec, Statuses,
    StepOutcome, StepResult,
};

/// What admission needs beyond the attached generation: whether this daemon is a hub, which
/// picks a group's hub slots or node slots and admits the hub-only groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionDeps {
    pub hub: bool,
}

/// Starts this lease's periodic driver over `registry`. Returns `None` unless `mode` is
/// [`RunnerMode::Rust`]. Native bindings are closed from here on.
pub fn start(
    mode: RunnerMode,
    registry: Arc<Registry>,
    deps: AdmissionDeps,
) -> Option<DriverHandle> {
    if mode != RunnerMode::Rust {
        return None;
    }
    registry.close_bindings();
    Some(DriverHandle::spawn(registry, deps))
}

#[cfg(test)]
mod tests;
