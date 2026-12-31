//! Where transcript mirroring starts for an attached session.

use std::fs::Metadata;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{BindingState, ConversationBindings};
use crate::model::ChannelConfig;
use crate::retention::RETENTION_DAYS;
use crate::store::StoreError;

/// One position in one transcript file. A replaced file has another device or inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptPoint {
    pub device: u64,
    pub inode: u64,
    pub offset: u64,
}

impl TranscriptPoint {
    /// The end of the file `metadata` describes.
    pub fn end_of(metadata: &Metadata) -> Self {
        let (device, inode) = identity(metadata);
        Self {
            device,
            inode,
            offset: metadata.len(),
        }
    }
}

#[cfg(unix)]
fn identity(metadata: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn identity(_metadata: &Metadata) -> (u64, u64) {
    (0, 0)
}

/// The start a new holder was published with.
#[derive(Debug, Clone, Copy)]
pub(super) struct KnownStart {
    point: TranscriptPoint,
    attached_at: DateTime<Utc>,
}

/// The key in a channel's `config_json` that holds each conversation's start.
pub const TELEGRAM_AGENT_TARGET_STARTS: &str = "telegram_agent_target_starts";

/// A start as stored beside its target.
#[derive(Deserialize)]
struct StoredStart {
    session: Uuid,
    #[serde(flatten)]
    point: TranscriptPoint,
    attached_at: DateTime<Utc>,
}

/// The conversation's stored start, when it was stored for this session on the same file.
fn stored_start(
    channel: &ChannelConfig,
    conversation_id: &str,
    session_id: Uuid,
    end: TranscriptPoint,
) -> Option<KnownStart> {
    let stored = channel
        .config_json
        .get(TELEGRAM_AGENT_TARGET_STARTS)?
        .get(conversation_id)?;
    let stored: StoredStart = serde_json::from_value(stored.clone()).ok()?;
    let point = stored.point;
    (stored.session == session_id
        && (point.device, point.inode) == (end.device, end.inode)
        && point.offset <= end.offset)
        .then_some(KnownStart {
            point,
            attached_at: stored.attached_at,
        })
}

/// Where mirroring starts for a session, as its readers see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentStart {
    pub offset: u64,
    /// The attachment is older than the stored messages are kept.
    pub expired: bool,
}

impl BindingState {
    /// Records a new holder's start. Without one, an earlier start no longer applies.
    pub(super) fn set_start(&mut self, session_id: Uuid, point: Option<TranscriptPoint>) {
        match point {
            Some(point) => {
                let attached_at = Utc::now();
                self.starts
                    .insert(session_id, KnownStart { point, attached_at });
            }
            None => {
                self.starts.remove(&session_id);
            }
        }
    }

    /// Records a restored holder's start. Of a session's several chats the latest one counts.
    pub(super) fn restore_start(&mut self, session_id: Uuid, start: Option<KnownStart>) {
        if let Some(start) = start
            && self
                .starts
                .get(&session_id)
                .is_none_or(|known| known.attached_at < start.attached_at)
        {
            self.starts.insert(session_id, start);
        }
    }
}

impl ConversationBindings {
    /// The start of a stored target's session. One that does not fit the session's transcript
    /// is replaced at once by the transcript's end, so no older text is sent to the chat.
    /// `None` when the transcript cannot be read.
    pub(super) async fn restored_start(
        &self,
        channel: &ChannelConfig,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<Option<KnownStart>, StoreError> {
        let Some(session) = self.comms.session(session_id).await? else {
            return Ok(None);
        };
        let Some(point) = self.start_of(&session).await else {
            return Ok(None);
        };
        if let Some(stored) = stored_start(channel, conversation_id, session_id, point) {
            return Ok(Some(stored));
        }
        tracing::warn!(%session_id, "transcript start replaced by the end of the transcript");
        let write = self.comms.set_telegram_agent_target(
            channel.id,
            conversation_id,
            Some(session_id),
            Some(point),
            &[],
        );
        if write.await.is_err() {
            tracing::warn!(%session_id, "transcript start not stored");
        }
        Ok(Some(KnownStart {
            point,
            attached_at: Utc::now(),
        }))
    }

    /// Where transcript mirroring starts for the session: the end of its transcript when it
    /// was last newly attached (Python's `_attachment_mirror_offsets`), `None` when unknown.
    /// The age is judged on every read, because a daemon can outlive the limit.
    pub fn attachment_start(&self, session_id: Uuid) -> Option<AttachmentStart> {
        let start = self.state().starts.get(&session_id).copied()?;
        Some(AttachmentStart {
            offset: start.point.offset,
            expired: Utc::now() - start.attached_at > TimeDelta::days(RETENTION_DAYS),
        })
    }
}
