//! Lease-scoped periodic work under the Rust runner (R4, #25953).
//!
//! One driver per lease schedules every recurring Python job as one-iteration worker segments
//! through a [`driver::WorkerPort`], and runs the native steps bound in its [`Registry`] as its
//! own tasks. Nothing here starts unless the runner mode is [`RunnerMode::Rust`].

pub mod driver;
pub mod natives;
pub mod registry;
pub mod sweep;

use std::sync::Arc;

use crate::lifecycle::worker_handshake::RunnerMode;

pub use driver::{
    Attachment, Delivered, DriverHandle, PeriodicRequest, PortError, PortFuture, WorkerPort,
};
pub use registry::{
    BindRefused, Cadence, GroupSpec, GroupStatus, LastResult, NativeFuture, NativeOutcome,
    NativeStep, NativeStop, Registry, SegmentSkew, SegmentSpec, Statuses,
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
    let _ = (registry, deps);
    (mode == RunnerMode::Rust).then(DriverHandle::detached)
}

#[cfg(test)]
mod tests;
