//! How far a session's transcript was handed to its chat, kept beside the transcript's index.
//!
//! Only the processor writes it. It holds no transcript text.

use std::fs::Metadata;
use std::io;
use std::path::Path;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::durable_file::durable_replace;
use serde::{Deserialize, Serialize};

use super::index::file_identity;
use super::index_sidecar_codec::{append_suffix, sidecar_path};
use crate::transcript_mirror::MirrorStart;

const SUFFIX: &str = ".mirror";
const OWNER_ONLY: u32 = 0o600;

/// Every reply that starts before `offset` was handed over or given up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MirrorPosition {
    device: u64,
    /// Since when the reply at `offset` could not be handed over.
    pub(crate) held_since: Option<DateTime<Utc>>,
    inode: u64,
    pub(crate) offset: u64,
}

impl MirrorPosition {
    pub(crate) fn new(metadata: &Metadata, offset: u64, held_since: Option<DateTime<Utc>>) -> Self {
        let (device, inode) = file_identity(metadata);
        Self {
            device,
            held_since,
            inode,
            offset,
        }
    }

    /// Whether the position belongs to this file and lies inside it.
    pub(crate) fn describes(&self, metadata: &Metadata) -> bool {
        (self.device, self.inode) == file_identity(metadata) && self.offset <= metadata.len()
    }

    /// Whether the reply here waited for as long as sent messages are kept.
    fn given_up(&self, kept_for: TimeDelta, now: DateTime<Utc>) -> bool {
        self.held_since
            .is_some_and(|since| now.signed_duration_since(since) >= kept_for)
    }
}

/// The saved position; `None` when it is missing or damaged.
pub(crate) fn load(path: &Path, cache_dir: &Path) -> io::Result<Option<MirrorPosition>> {
    match std::fs::read(append_suffix(&sidecar_path(path, cache_dir)?, SUFFIX)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn save(path: &Path, cache_dir: &Path, position: &MirrorPosition) -> io::Result<()> {
    let bytes = serde_json::to_vec(position).map_err(io::Error::other)?;
    let target = append_suffix(&sidecar_path(path, cache_dir)?, SUFFIX);
    durable_replace(&target, &bytes, OWNER_ONLY)
}

pub(crate) fn discard(path: &Path, cache_dir: &Path) -> io::Result<()> {
    match std::fs::remove_file(append_suffix(&sidecar_path(path, cache_dir)?, SUFFIX)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Where a new registration starts to hand over text: the end of the file without a known
/// attachment. The flag asks for one warning, because an attached chat may miss replies
/// written while no processor ran.
pub(crate) fn floor(
    start: Option<MirrorStart>,
    position: Option<MirrorPosition>,
    metadata: &Metadata,
    now: DateTime<Utc>,
) -> (u64, bool) {
    let size = metadata.len();
    let Some(start) = start else {
        return (size, false);
    };
    if start.offset > size {
        return (size, true);
    }
    match position.filter(|position| position.describes(metadata)) {
        // The replies after it were sent, and the rows that prove it may be deleted by now.
        Some(position) if position.given_up(start.kept_for, now) => (size, true),
        Some(position) => (start.offset.max(position.offset), false),
        None if start.expired => (size, true),
        None => (start.offset, false),
    }
}
