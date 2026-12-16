//! The Sessions transcript mirror over Python's worker ops: `communications.mirror_session_message`,
//! `retry_transcript_deliveries`, `transcript_mirror_start_offset`, `hold_transcript_message`
//! and `get_transcript_delivery` (`worker/ops.py`, `worker/session_transcript_mirror.py`).
//!
//! Dormant: nothing in production builds this yet, and the message processor keeps its
//! unbound seam until activation.

use gobby_core::route_family::BoxFut;
use gobby_sessions::transcript_mirror::{Effect, MirrorError, TranscriptMirror};
use serde_json::{Map, Value};

use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

/// The transcript mirror owner, reached through the attached worker generation.
pub struct WorkerTranscriptMirror<C = WorkerLink> {
    ops: WorkerOps<C>,
}

impl<C> WorkerTranscriptMirror<C> {
    pub fn new(ops: WorkerOps<C>) -> Self {
        Self { ops }
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> WorkerTranscriptMirror<C> {
    fn call<'a, T: Send + 'a>(&'a self, _op: &'static str, _params: Value) -> Effect<'a, T> {
        let _ops = &self.ops;
        let pending: BoxFut<'a, Result<T, MirrorError>> =
            Box::pin(async { Err(MirrorError::SeamUnavailable) });
        pending
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> TranscriptMirror for WorkerTranscriptMirror<C> {
    fn mirror_session_message<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
        _content: &'a str,
        _metadata: Option<&'a Map<String, Value>>,
    ) -> Effect<'a, ()> {
        self.call("communications.mirror_session_message", Value::Null)
    }

    fn retry_transcript_deliveries<'a>(&'a self, _session_id: &'a str) -> Effect<'a, ()> {
        self.call("communications.retry_transcript_deliveries", Value::Null)
    }

    fn transcript_mirror_start_offset<'a>(&'a self, _session_id: &'a str) -> Effect<'a, u64> {
        self.call("communications.transcript_mirror_start_offset", Value::Null)
    }

    fn hold_transcript_message<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
        _content: &'a str,
        _metadata: &'a Map<String, Value>,
    ) -> Effect<'a, ()> {
        self.call("communications.hold_transcript_message", Value::Null)
    }

    fn get_transcript_delivery<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
    ) -> Effect<'a, bool> {
        self.call("communications.get_transcript_delivery", Value::Null)
    }
}
