//! The Sessions transcript mirror over Python's worker ops: `communications.mirror_session_message`,
//! `retry_transcript_deliveries`, `transcript_mirror_start_offset`, `hold_transcript_message`
//! and `get_transcript_delivery` (`worker/ops.py`, `worker/session_transcript_mirror.py`).
//!
//! The session-end processor mirrors through it.

use std::sync::Arc;

use chrono::TimeDelta;
use gobby_comms::retention::RETENTION_DAYS;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::transcript_mirror::{Effect, MirrorError, MirrorStart, TranscriptMirror};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};

/// The one failure text: the worker's own message can carry transcript content.
const FAILED: &str = "the transcript mirror owner failed";

fn failed() -> MirrorError {
    MirrorError::Failed(FAILED.to_owned())
}

/// The transcript mirror owner, reached through the attached worker generation.
pub struct WorkerTranscriptMirror<C = WorkerLink> {
    pool: Arc<Pool>,
    ops: WorkerOps<C>,
}

impl<C> WorkerTranscriptMirror<C> {
    pub fn new(pool: Arc<Pool>, ops: WorkerOps<C>) -> Self {
        Self { pool, ops }
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> WorkerTranscriptMirror<C> {
    fn call<'a, T: DeserializeOwned + Send + 'a>(
        &'a self,
        op: &'static str,
        params: Value,
    ) -> Effect<'a, T> {
        Box::pin(async move {
            match self
                .ops
                .under_lease(&self.pool)
                .invoke(op, params, Instant::now() + INVOKE_DEADLINE)
                .await
            {
                Ok(reply) => serde_json::from_value(reply).map_err(|_| failed()),
                Err(OpError::OpFailed(_) | OpError::Deadline) => Err(failed()),
                Err(
                    OpError::NotServing
                    | OpError::UnknownCommand
                    | OpError::Unwritten
                    | OpError::Channel
                    | OpError::Inadmissible,
                ) => Err(MirrorError::SeamUnavailable),
            }
        })
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> TranscriptMirror for WorkerTranscriptMirror<C> {
    fn mirror_session_message<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        metadata: Option<&'a Map<String, Value>>,
    ) -> Effect<'a, ()> {
        self.call(
            "communications.mirror_session_message",
            json!({
                "session_id": session_id,
                "message_id": message_id,
                "content": content,
                "metadata": metadata,
            }),
        )
    }

    fn retry_transcript_deliveries<'a>(&'a self, session_id: &'a str) -> Effect<'a, ()> {
        self.call(
            "communications.retry_transcript_deliveries",
            json!({"session_id": session_id}),
        )
    }

    fn transcript_mirror_start_offset<'a>(
        &'a self,
        session_id: &'a str,
    ) -> Effect<'a, Option<MirrorStart>> {
        let answer = self.call::<u64>(
            "communications.transcript_mirror_start_offset",
            json!({"session_id": session_id}),
        );
        // Python answers 0 for a session it has not attached since it started.
        Box::pin(async move {
            Ok(Some(answer.await?)
                .filter(|offset| *offset > 0)
                .map(|offset| MirrorStart {
                    offset,
                    expired: false,
                    kept_for: TimeDelta::days(RETENTION_DAYS),
                }))
        })
    }

    fn hold_transcript_message<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        metadata: &'a Map<String, Value>,
    ) -> Effect<'a, ()> {
        self.call(
            "communications.hold_transcript_message",
            json!({
                "session_id": session_id,
                "message_id": message_id,
                "content": content,
                "metadata": metadata,
            }),
        )
    }

    fn get_transcript_delivery<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> Effect<'a, bool> {
        self.call(
            "communications.get_transcript_delivery",
            json!({"session_id": session_id, "message_id": message_id}),
        )
    }
}

#[cfg(test)]
mod lost_lease_tests;
