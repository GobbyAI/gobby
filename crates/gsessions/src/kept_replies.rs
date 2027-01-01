//! Replies whose send and hold both failed to reach the mirror owner, kept in memory.
//!
//! The ledger decides order and delivers once, so a kept reply is only ever held again,
//! never sent. Its text lives as long as the registration, is never written to disk and
//! never logged.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};

use crate::transcript_mirror::{MirrorError, PassWaits, TranscriptMirror};

/// One text block that waits for the owner.
#[derive(Clone)]
pub(crate) struct KeptReply {
    pub(crate) message_id: String,
    pub(crate) order: Map<String, Value>,
    pub(crate) text: String,
}

#[derive(Default)]
struct State {
    /// The attachment position the owner last answered, as it answered it.
    attachment: u64,
    /// The replies in transcript order, each with the attachment position it was kept under.
    replies: VecDeque<(u64, KeptReply)>,
}

/// What a registration remembers about its mirror owner between passes.
#[derive(Default)]
pub(crate) struct KeptReplies {
    pub(crate) waits: PassWaits,
    state: Mutex<State>,
}

impl KeptReplies {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn note_attachment(&self, position: u64) {
        self.state().attachment = position;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.state().replies.is_empty()
    }

    pub(crate) fn keep(&self, reply: KeptReply) {
        let mut state = self.state();
        let attachment = state.attachment;
        state.replies.push_back((attachment, reply));
    }

    pub(crate) fn forget(&self) {
        self.state().replies.clear();
    }

    /// Holds the kept replies in order and stops at the first one the owner does not take.
    ///
    /// A reply kept under another attachment is dropped: a later chat may start at any
    /// position, also a smaller one. Position 0 keeps it, because a restarted owner knows
    /// no attachment until it is made again.
    pub(crate) async fn hold(
        &self,
        mirror: &dyn TranscriptMirror,
        session: &str,
    ) -> Result<(), MirrorError> {
        if self.is_empty() {
            return Ok(());
        }
        let position = mirror.transcript_mirror_start_offset(session).await?;
        self.state()
            .replies
            .retain(|(kept_under, _)| position == 0 || position == *kept_under);
        loop {
            // Copied, so a pass that is given up here still has the reply.
            let next = self.state().replies.front().cloned();
            let Some((_, reply)) = next else {
                return Ok(());
            };
            let hold = mirror.hold_transcript_message(
                session,
                &reply.message_id,
                &reply.text,
                &reply.order,
            );
            match hold.await {
                Err(error) if error.is_unreached() => return Err(error),
                Err(error) => {
                    let class = error.class();
                    tracing::warn!(key = %reply.message_id, class, "Holding transcript block failed");
                }
                Ok(()) => {}
            }
            self.state().replies.pop_front();
        }
    }
}
