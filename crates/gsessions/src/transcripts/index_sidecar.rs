use std::fs::Metadata;
use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use gobby_core::durable_file::exclusive_lock_file;
use serde_json::Value;
use uuid::Uuid;

use super::gzip_seek::{DEFAULT_BLOCK_SIZE, ensure_gzip_block_index};
use super::index::{TranscriptIndex, check_same_snapshot, check_snapshot, mtime_ns, scan_index};
use super::index_journal::{load, publish_append, publish_base};
use super::index_resume::{can_resume, ends_line};
use super::index_sidecar_codec::{
    Checkpoint, Identity, Payload, append_suffix, sidecar_path, source_prefix,
};
use super::message_stats::MessageStats;
use super::parser::CliFormat;
use super::raw_read::TranscriptFile;
use super::reader::LineSource;
use super::render::RenderState;
use super::window::render_resumable_tail;

pub fn load_index_sidecar(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
) -> io::Result<Option<TranscriptIndex>> {
    load_sidecar(path.into(), cache_dir, format, session_id, false)
}

fn load_sidecar(
    file: TranscriptFile<'_>,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
    allow_append: bool,
) -> io::Result<Option<TranscriptIndex>> {
    let sidecar = sidecar_path(file.path, cache_dir)?;
    if !sidecar.try_exists()? {
        return Ok(None);
    }
    let _guard = exclusive_lock_file(&append_suffix(&sidecar, ".lock"))?;
    let metadata = file.open()?.metadata()?;
    let loaded = load_matching(&sidecar, file, &metadata, format, session_id, allow_append)?;
    Ok(loaded.map(|(payload, _)| payload.index))
}

/// Where a live reader continues after a restart.
pub(crate) struct ResumePoint {
    pub(crate) offset: u64,
    pub(crate) next_parser_index: usize,
    pub(crate) parser_state: Value,
    pub(crate) stats: MessageStats,
    /// The last group, when the index holds any: still open unless a hidden prompt ended it.
    pub(crate) render: Option<RenderState>,
}

/// Loads the point a persisted index reached. The transcript may have grown since, except
/// for Droid, whose parser cannot continue from a saved index. An index that ends inside a
/// line is refused, because continuing from it would lose the rest of that record.
pub(crate) fn load_resume_point(
    file: TranscriptFile<'_>,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
) -> io::Result<Option<ResumePoint>> {
    let allow_append = format != CliFormat::Droid;
    let Some(index) = load_sidecar(file, cache_dir, format, session_id, allow_append)? else {
        return Ok(None);
    };
    if index.seek_mode != "byte" || !ends_line(file, index.size)? {
        return Ok(None);
    }
    let mut tail = render_resumable_tail(file, format, session_id, &index, Utc::now)?;
    if tail.degraded {
        return Ok(None);
    }
    let group_start = index
        .boundaries
        .last()
        .map(|boundary| boundary.parsed_index_start);
    Ok(Some(ResumePoint {
        offset: index.size,
        next_parser_index: index.next_parser_index,
        parser_state: index.parser_state,
        stats: index.session_stats,
        render: tail.groups.pop().zip(group_start).map(|(message, start)| {
            let mut state = RenderState::restore(message, index.tool_first_open, start);
            if index.last_group_closed {
                state.close_current();
            }
            state
        }),
    }))
}

/// Saves the index of a transcript that is still the file its caller processed in full:
/// same identity, size and modification time as `processed`. A file replaced or grown
/// since then is refused, so this never saves a record the caller has not processed.
pub(crate) fn persist_index_at(
    file: TranscriptFile<'_>,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
    processed: &Metadata,
) -> io::Result<()> {
    build_or_extend(
        file,
        cache_dir,
        format,
        session_id,
        Some(processed),
        Utc::now,
    )
    .map(drop)
}

/// Removes a replaced transcript's index. The lock file stays: a new one would let two
/// writers hold different locks.
pub(crate) fn discard_index_sidecar(path: &Path, cache_dir: &Path) -> io::Result<()> {
    let sidecar = sidecar_path(path, cache_dir)?;
    let _guard = exclusive_lock_file(&append_suffix(&sidecar, ".lock"))?;
    for suffix in ["", ".journal", ".checkpoint"] {
        match std::fs::remove_file(append_suffix(&sidecar, suffix)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn get_or_build(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
    clock: impl Fn() -> DateTime<Utc> + Send + 'static,
) -> io::Result<TranscriptIndex> {
    build_or_extend(path.into(), cache_dir, format, session_id, None, clock)
}

fn build_or_extend(
    file: TranscriptFile<'_>,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
    expected: Option<&Metadata>,
    clock: impl Fn() -> DateTime<Utc> + Send + 'static,
) -> io::Result<TranscriptIndex> {
    let sidecar = sidecar_path(file.path, cache_dir)?;
    let _guard = exclusive_lock_file(&append_suffix(&sidecar, ".lock"))?;
    let (mut lines, mut metadata) = LineSource::open(file)?;
    if matches!(lines, LineSource::Archive(None)) {
        if file.folder.is_some() {
            // The block index is built by path, which a held folder must not fall back to.
            return Err(io::ErrorKind::Unsupported.into());
        }
        ensure_gzip_block_index(file.path, DEFAULT_BLOCK_SIZE)?;
        (lines, metadata) = LineSource::open(file)?;
    }
    if let Some(expected) = expected {
        check_same_snapshot(expected, &metadata)?;
    }
    if let Some((prior, checkpoint)) =
        load_matching(&sidecar, file, &metadata, format, session_id, true)?
    {
        if prior.index.size == metadata.len() && prior.index.mtime_ns == mtime_ns(&metadata)? {
            return Ok(prior.index);
        }
        if can_resume(file, format, &prior.index)? {
            let cursor = prior.index.next_parser_index;
            let index = scan_index(
                file,
                &lines,
                &metadata,
                format,
                session_id,
                Some(prior.index),
                clock,
            )?;
            let identity = Identity::capture(file, index.size, prior.identity.generation)?;
            check_snapshot(file, &metadata)?;
            let payload = Payload {
                identity,
                source_prefix_sha256: None,
                index,
            };
            publish_append(&sidecar, &payload, &checkpoint, cursor)?;
            return Ok(payload.index);
        }
    }
    let index = scan_index(file, &lines, &metadata, format, session_id, None, clock)?;
    let source_prefix_sha256 = if index.seek_mode == "byte" {
        Some(source_prefix(file, index.size)?)
    } else {
        None
    };
    let identity = Identity::capture(file, index.size, Uuid::new_v4().simple().to_string())?;
    check_snapshot(file, &metadata)?;
    let payload = Payload {
        identity,
        source_prefix_sha256,
        index,
    };
    publish_base(&sidecar, &payload)?;
    Ok(payload.index)
}

fn load_matching(
    sidecar: &Path,
    file: TranscriptFile<'_>,
    metadata: &Metadata,
    format: CliFormat,
    session_id: &str,
    allow_append: bool,
) -> io::Result<Option<(Payload, Checkpoint)>> {
    let (payload, mut checkpoint, base_size) = match load(sidecar) {
        Ok(loaded) => loaded,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if !payload.matches_snapshot(file, metadata, format, session_id, allow_append)? {
        return Ok(None);
    }
    check_snapshot(file, metadata)?;
    if checkpoint.journal_size > base_size && publish_base(sidecar, &payload).is_ok() {
        checkpoint.journal_size = 0;
    }
    Ok(Some((payload, checkpoint)))
}
