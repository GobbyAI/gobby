//! Adapter sends over Python's `communications.send` worker op (`worker/ops.py`,
//! `worker/services.py`), until COMMS-2's adapters own the connections (CP-WAVE5-CUT).
//!
//! Dormant: nothing in production builds this yet, and the communications family keeps its
//! send rows on Python until CP-WAVE3-CUT.

use gobby_comms::send::{CommsSend, SendCall, SendError, SendRequest};

use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

/// The send owner, reached through the attached worker generation.
pub struct WorkerCommsSend<C = WorkerLink> {
    ops: WorkerOps<C>,
}

impl<C> WorkerCommsSend<C> {
    pub fn new(ops: WorkerOps<C>) -> Self {
        Self { ops }
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> CommsSend for WorkerCommsSend<C> {
    fn send<'a>(&'a self, _request: &'a SendRequest) -> SendCall<'a> {
        let _ = &self.ops;
        Box::pin(async { Err(SendError::Raised(String::new())) })
    }
}
