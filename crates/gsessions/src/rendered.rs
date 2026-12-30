//! One session's rendered transcript, resolved once and paged by window: Python's
//! `TranscriptReader._resolve_windowable` and `_render` for the message routes and tools.
//!
//! Ownership is checked from the row before any path is opened, so a refused session costs
//! no transcript I/O. The live transcript wins while it is a file; otherwise the archive under
//! the configured root serves.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;
use uuid::Uuid;

use crate::model::SessionRow;
use crate::transcript_service::effective_source;
use crate::transcripts::index::{TranscriptIndex, build_index_with_clock};
use crate::transcripts::parser::CliFormat;
use crate::transcripts::raw_read::{
    ConfinedPrimary, TranscriptFile, archive_file_name, regular_file_metadata,
};
use crate::transcripts::reader::{cli_format, read_flat_file};
use crate::transcripts::window::{WindowRequest, WindowResult, render_indexed_window};

/// Python's `require_local_session_ownership`: the row's owner must be this machine. The
/// error is Python's `RemoteSessionOwnershipError` text. A row always names its owner, so
/// Python's `unassigned` cannot arise; a missing local identity reads `unavailable`.
pub(crate) fn require_local(row: &SessionRow, local: Option<Uuid>) -> Result<(), String> {
    match local {
        Some(local) if !local.is_nil() && local == row.machine_id => Ok(()),
        _ => Err(format!(
            "Session {} belongs to remote machine {}; local machine is {}",
            row.id,
            row.machine_id,
            local.map_or_else(|| "unavailable".to_owned(), |local| local.to_string()),
        )),
    }
}

/// The file a snapshot reads. A live transcript opens through its held folder.
enum Source {
    Live(ConfinedPrimary),
    Archive(PathBuf),
}

impl Source {
    fn file(&self) -> TranscriptFile<'_> {
        match self {
            Self::Live(primary) => primary.file(),
            Self::Archive(path) => path.into(),
        }
    }
}

/// A resolved transcript and its boundary index, built once.
pub(crate) struct Snapshot {
    source: Source,
    format: CliFormat,
    session: String,
    index: TranscriptIndex,
}

impl Snapshot {
    /// The regular live transcript, else the regular archive, of a locally owned row. A
    /// live path outside `live_roots` counts as missing. Returns `None` when neither path
    /// selects a regular file. A selected live file's read error is returned without
    /// consulting the archive. Blocking.
    pub(crate) fn open(
        row: &SessionRow,
        live_roots: &[PathBuf],
        archive_root: &Path,
    ) -> io::Result<Option<Self>> {
        let live = row
            .transcript_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .and_then(|path| ConfinedPrimary::new(path.into(), live_roots).ok())
            .filter(ConfinedPrimary::is_live);
        let archive = || {
            let name = archive_file_name(&row.external_id)?;
            Some(archive_root.join(name)).filter(|path| regular_file_metadata(path).is_some())
        };
        let Some(source) = live
            .map(Source::Live)
            .or_else(|| archive().map(Source::Archive))
        else {
            return Ok(None);
        };
        let format = cli_format(&effective_source(source.file(), &row.source)?);
        let session = row.id.to_string();
        // Python reads an archive it cannot decompress as no transcript.
        let index = match build_index_with_clock(source.file(), format, &session, chrono::Utc::now)
        {
            Ok(index) => index,
            Err(error)
                if matches!(source, Source::Archive(_))
                    && matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
                    ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        Ok(Some(Self {
            source,
            format,
            session,
            index,
        }))
    }

    /// One window of this snapshot. Blocking.
    pub(crate) fn window(&self, request: WindowRequest) -> io::Result<WindowResult> {
        render_indexed_window(
            self.source.file(),
            self.format,
            &self.session,
            &self.index,
            request,
            chrono::Utc::now,
        )
    }

    pub(crate) fn flat_window(
        &self,
        limit: usize,
        offset: usize,
        role: Option<&str>,
    ) -> io::Result<(Vec<Value>, usize)> {
        let rows = read_flat_file(
            self.source.file(),
            self.format,
            &self.session,
            limit,
            offset,
            role,
        )?;
        Ok((rows, self.index.parsed_message_count))
    }
}

/// Python's empty `WindowResult` for a session with nothing to read.
pub(crate) fn empty() -> WindowResult {
    WindowResult {
        groups: Vec::new(),
        returned_count: 0,
        total_groups: 0,
        parsed_message_count: 0,
        degraded: false,
        degraded_reason: None,
    }
}

#[cfg(all(test, unix))]
mod tests;
