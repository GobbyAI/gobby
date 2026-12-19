//! The session-end lane: the session processor slot. The lane builds the processor over its
//! own host; building it starts no poll loop and registers no session.

use std::sync::Arc;

use gobby_sessions::processor::Processor;

use super::LaneHandles;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

mod host;
#[cfg(test)]
mod tests;

pub(super) fn processor(handles: &LaneHandles) -> Option<Arc<Processor>> {
    processor_with(handles, WorkerOps::clone(&handles.worker_ops))
}

/// The processor whose transcript mirror reaches the worker through `ops`.
fn processor_with<C: WorkerChannel + Send + Sync + 'static>(
    handles: &LaneHandles,
    ops: WorkerOps<C>,
) -> Option<Arc<Processor>> {
    // The transcript-processing job's index cache (sessions_jobs.rs); the processor keeps its
    // own indexes below it.
    let cache_dir = handles.home.join("cache").join("transcript-indexes");
    let host = host::EndProcessorHost::new(handles, ops);
    Some(Arc::new(Processor::new(Arc::new(host), cache_dir)))
}
