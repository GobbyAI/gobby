//! The Sessions transcript mirror over Python's worker ops: `communications.mirror_session_message`,
//! `retry_transcript_deliveries`, `transcript_mirror_start_offset`, `hold_transcript_message`
//! and `get_transcript_delivery` (`worker/ops.py`, `worker/session_transcript_mirror.py`).
//!
//! The session-end processor mirrors through it.

use std::sync::Arc;
use std::time::Duration;

use chrono::TimeDelta;
use gobby_comms::retention::RETENTION_DAYS;
use gobby_core::config::exact_key_default;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::transcript_mirror::{
    Effect, MirrorError, MirrorStart, PassWaits, TranscriptMirror,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, QUEUE_FULL, WorkerOps};

/// How long the calls of one pass wait together for places in the worker's queue.
pub(crate) const PLACE_WAIT_KEY: &str = "python_worker.place_wait_ms";

/// The registry's maximum for [`PLACE_WAIT_KEY`]. A session-end flush and a turn completion
/// each end after 5 s, so one pass has to wait less than that.
const MAX_PLACE_WAIT_MS: u64 = 4000;

/// The one failure text: the worker's own message can carry transcript content.
const FAILED: &str = "the transcript mirror owner failed";

fn failed() -> MirrorError {
    MirrorError::Failed(FAILED.to_owned())
}

/// The transcript mirror owner, reached through the attached worker generation.
pub struct WorkerTranscriptMirror<C = WorkerLink> {
    pool: Arc<Pool>,
    ops: WorkerOps<C>,
    place_wait: Duration,
}

impl<C> WorkerTranscriptMirror<C> {
    /// Waits for places as long as the registry's default for [`PLACE_WAIT_KEY`] allows.
    pub fn new(pool: Arc<Pool>, ops: WorkerOps<C>) -> Self {
        Self {
            pool,
            ops,
            place_wait: place_wait(None),
        }
    }

    /// Takes the active value of [`PLACE_WAIT_KEY`].
    pub(crate) fn with_place_wait(mut self, active: Option<&Value>) -> Self {
        self.place_wait = place_wait(active);
        self
    }
}

/// The active wait limit, or the registry default. A value above [`MAX_PLACE_WAIT_MS`]
/// counts as that maximum, so no configuration can outlast a session-end flush.
fn place_wait(active: Option<&Value>) -> Duration {
    let millis = active
        .and_then(Value::as_u64)
        .or_else(|| exact_key_default(PLACE_WAIT_KEY)?.as_u64())
        .expect("the compiled registry declares a place wait");
    Duration::from_millis(millis.min(MAX_PLACE_WAIT_MS))
}

impl<C: WorkerChannel + Send + Sync + 'static> WorkerTranscriptMirror<C> {
    fn call<'a, T: DeserializeOwned + Send + 'a>(
        &'a self,
        op: &'static str,
        params: Value,
    ) -> Effect<'a, T> {
        Box::pin(async move {
            // One pass makes any number of calls, so they share its wait. With nothing left
            // of it a call still tries once.
            let waits = PassWaits::current();
            let begun = Instant::now();
            let place_until = begun + self.place_wait.saturating_sub(waits.spent());
            let answer = self
                .ops
                .under_lease(&self.pool)
                .invoke_with_place_until(
                    op,
                    params,
                    place_until,
                    begun + INVOKE_DEADLINE,
                    &mut |waited| waits.add(waited),
                )
                .await;
            match answer {
                Ok(reply) => serde_json::from_value(reply).map_err(|_| failed()),
                Err((_, QUEUE_FULL)) => Err(MirrorError::QueueFull),
                Err((OpError::OpFailed(_) | OpError::Deadline, _)) => Err(failed()),
                Err((
                    OpError::NotServing
                    | OpError::UnknownCommand
                    | OpError::Unwritten
                    | OpError::Channel
                    | OpError::Inadmissible,
                    _,
                )) => Err(MirrorError::SeamUnavailable),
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
mod full_queue_tests;
#[cfg(test)]
mod lost_lease_tests;
