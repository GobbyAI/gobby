//! Where transcript mirroring starts for an attached session.

use std::fs::Metadata;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{BindingState, ConversationBindings};
use crate::retention::RETENTION_DAYS;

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
}

impl ConversationBindings {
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
