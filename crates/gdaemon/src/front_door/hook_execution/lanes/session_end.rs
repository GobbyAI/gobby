//! The session-end lane: the session processor slot. Unbound: no processor, as the door has
//! none today.

use std::sync::Arc;

use gobby_sessions::processor::Processor;

use super::LaneHandles;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

#[cfg(test)]
mod tests;

pub(super) fn processor(handles: &LaneHandles) -> Option<Arc<Processor>> {
    processor_with(handles, WorkerOps::clone(&handles.worker_ops))
}

/// The processor whose transcript mirror reaches the worker through `ops`.
fn processor_with<C: WorkerChannel + Send + Sync + 'static>(
    _handles: &LaneHandles,
    _ops: WorkerOps<C>,
) -> Option<Arc<Processor>> {
    None
}
