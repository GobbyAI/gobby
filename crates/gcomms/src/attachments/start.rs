//! Where transcript mirroring starts for an attached session.

use std::fs::Metadata;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    BindingState, ConversationBindings, TELEGRAM, TranscriptBindingGuard, restorable, targets_of,
};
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

impl KnownStart {
    fn seen(self) -> AttachmentStart {
        AttachmentStart {
            offset: self.point.offset,
            expired: Utc::now() - self.attached_at > TimeDelta::days(RETENTION_DAYS),
        }
    }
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

/// A stored target's start could not be read or stored.
#[derive(Debug, thiserror::Error)]
#[error("transcript start unavailable")]
pub struct StartUnavailable;

/// The channel's stored conversations that a restore would give to the session.
fn stored_conversations(channel: &ChannelConfig, session_id: Uuid) -> impl Iterator<Item = &str> {
    targets_of(channel)
        .filter(|_| channel.channel_type == TELEGRAM)
        .into_iter()
        .flatten()
        .filter(move |(conversation_id, target)| {
            let target = target.as_str().and_then(|text| Uuid::parse_str(text).ok());
            restorable(conversation_id) && target == Some(session_id)
        })
        .map(|(conversation_id, _)| conversation_id.as_str())
}

/// Whether a stored target of the channel names the session, so that a restore attaches it.
pub fn stored_target_names(channel: &ChannelConfig, session_id: Uuid) -> bool {
    stored_conversations(channel, session_id).next().is_some()
}

impl TranscriptBindingGuard<'_> {
    /// Where mirroring starts for a session that only stored targets name, as a restore would
    /// find it: the latest attachment counts. `channels` holds the enabled channels' rows, read
    /// under this guard. A start that could not be stored is an error, because the next read
    /// would find a later one.
    pub async fn stored_start(
        &self,
        channels: &[ChannelConfig],
        session_id: Uuid,
    ) -> Result<Option<AttachmentStart>, StartUnavailable> {
        let mut latest: Option<KnownStart> = None;
        for channel in channels {
            for conversation_id in stored_conversations(channel, session_id) {
                let find = self
                    .bindings
                    .find_start(channel, conversation_id, session_id);
                let Ok(Some((start, true))) = find.await else {
                    return Err(StartUnavailable);
                };
                if latest.is_none_or(|known| known.attached_at < start.attached_at) {
                    latest = Some(start);
                }
            }
        }
        Ok(latest.map(KnownStart::seen))
    }
}

impl ConversationBindings {
    /// The start of a stored target's session, `None` when its transcript cannot be read. A
    /// start that was not stored holds until the next restart.
    pub(super) async fn restored_start(
        &self,
        channel: &ChannelConfig,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<Option<KnownStart>, StoreError> {
        let found = self
            .find_start(channel, conversation_id, session_id)
            .await?;
        Ok(found.map(|(start, _)| start))
    }

    /// The start of a stored target's session, and whether it is stored. One that does not fit
    /// the session's transcript is replaced at once by the transcript's end, so no older text is
    /// sent to the chat. `None` when the transcript cannot be read.
    async fn find_start(
        &self,
        channel: &ChannelConfig,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<Option<(KnownStart, bool)>, StoreError> {
        let Some(session) = self.comms.session(session_id).await? else {
            return Ok(None);
        };
        let Some(point) = self.start_of(&session).await else {
            return Ok(None);
        };
        if let Some(stored) = stored_start(channel, conversation_id, session_id, point) {
            return Ok(Some((stored, true)));
        }
        tracing::warn!(%session_id, "transcript start replaced by the end of the transcript");
        let write =
            self.comms
                .store_telegram_agent_start(channel.id, conversation_id, session_id, point);
        let stored = write.await.is_ok();
        if !stored {
            tracing::warn!(%session_id, "transcript start not stored");
        }
        let attached_at = Utc::now();
        Ok(Some((KnownStart { point, attached_at }, stored)))
    }

    /// Where transcript mirroring starts for the session: the end of its transcript when it
    /// was last newly attached (Python's `_attachment_mirror_offsets`), `None` when unknown or
    /// when no chat in memory holds the session: a start remembered past a detach is not the
    /// start of a target stored since. The age is judged on every read, because a daemon can
    /// outlive the limit.
    pub fn attachment_start(&self, session_id: Uuid) -> Option<AttachmentStart> {
        let state = self.state();
        if !state.holds(session_id) {
            return None;
        }
        state.starts.get(&session_id).copied().map(KnownStart::seen)
    }

    /// Where a reader of the session's transcript begins: byte 0 when its chat's start is
    /// unknown, as in Python, and `None` when no chat in memory holds the session. One lock
    /// covers both answers, so a detach in between never turns into byte 0.
    pub fn mirror_offset(&self, session_id: Uuid) -> Option<u64> {
        let state = self.state();
        state.holds(session_id).then(|| {
            let start = state.starts.get(&session_id);
            start.map_or(0, |start| start.point.offset)
        })
    }
}
