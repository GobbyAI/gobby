use std::fs::Metadata;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{DateTime, Utc};
use gobby_core::durable_file::exclusive_lock_file;
use serde_json::Value;
use uuid::Uuid;

use super::gzip_seek::{DEFAULT_BLOCK_SIZE, ensure_gzip_block_index};
use super::index::{TranscriptIndex, check_same_snapshot, check_snapshot, mtime_ns, scan_index};
use super::index_journal::{load, publish_append, publish_base};
use super::index_resume::can_resume;
use super::index_sidecar_codec::{
    Checkpoint, Identity, Payload, append_suffix, sidecar_path, source_prefix,
};
use super::parser::CliFormat;
use super::raw_read::open_regular_io;
use super::reader::LineSource;
use super::render::RenderState;
use super::window::render_resumable_tail;

pub fn load_index_sidecar(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
) -> io::Result<Option<TranscriptIndex>> {
    load_sidecar(path, cache_dir, format, session_id, false)
}

fn load_sidecar(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
    allow_append: bool,
) -> io::Result<Option<TranscriptIndex>> {
    let sidecar = sidecar_path(path, cache_dir)?;
    if !sidecar.try_exists()? {
        return Ok(None);
    }
    let _guard = exclusive_lock_file(&append_suffix(&sidecar, ".lock"))?;
    let metadata = open_regular_io(path)?.metadata()?;
    let loaded = load_matching(&sidecar, path, &metadata, format, session_id, allow_append)?;
    Ok(loaded.map(|(payload, _)| payload.index))
}

/// Where a live reader continues after a restart.
pub(crate) struct ResumePoint {
    pub(crate) offset: u64,
    pub(crate) next_parser_index: usize,
    pub(crate) parser_state: Value,
    /// The last group, still open, when the index holds any.
    pub(crate) render: Option<RenderState>,
}

/// Loads the point a persisted index reached. The transcript may have grown since, except
/// for Droid, whose parser cannot continue from a saved index. An index that ends inside a
/// line is refused, because continuing from it would lose the rest of that record.
pub(crate) fn load_resume_point(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
) -> io::Result<Option<ResumePoint>> {
    let allow_append = format != CliFormat::Droid;
    let Some(index) = load_sidecar(path, cache_dir, format, session_id, allow_append)? else {
        return Ok(None);
    };
    if index.seek_mode != "byte" || !ends_line(path, index.size)? {
        return Ok(None);
    }
    let mut tail = render_resumable_tail(path, format, session_id, &index, Utc::now)?;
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
        render: tail
            .groups
            .pop()
            .zip(group_start)
            .map(|(message, start)| RenderState::restore(message, index.tool_first_open, start)),
    }))
}

fn ends_line(path: &Path, size: u64) -> io::Result<bool> {
    if size == 0 {
        return Ok(true);
    }
    let mut file = open_regular_io(path)?;
    file.seek(SeekFrom::Start(size - 1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last == *b"\n")
}

/// Saves the index of a transcript that is still the file its caller processed in full:
/// same identity, size and modification time as `processed`. A file replaced or grown
/// since then is refused, so this never saves a record the caller has not processed.
pub(crate) fn persist_index_at(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
    processed: &Metadata,
) -> io::Result<()> {
    build_or_extend(
        path,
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
    build_or_extend(path, cache_dir, format, session_id, None, clock)
}

fn build_or_extend(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
    expected: Option<&Metadata>,
    clock: impl Fn() -> DateTime<Utc> + Send + 'static,
) -> io::Result<TranscriptIndex> {
    let sidecar = sidecar_path(path, cache_dir)?;
    let _guard = exclusive_lock_file(&append_suffix(&sidecar, ".lock"))?;
    let (mut lines, mut metadata) = LineSource::open(path)?;
    if matches!(lines, LineSource::Archive(None)) {
        ensure_gzip_block_index(path, DEFAULT_BLOCK_SIZE)?;
        (lines, metadata) = LineSource::open(path)?;
    }
    if let Some(expected) = expected {
        check_same_snapshot(expected, &metadata)?;
    }
    if let Some((prior, checkpoint)) =
        load_matching(&sidecar, path, &metadata, format, session_id, true)?
    {
        if prior.index.size == metadata.len() && prior.index.mtime_ns == mtime_ns(&metadata)? {
            return Ok(prior.index);
        }
        if can_resume(path, format, &prior.index)? {
            let cursor = prior.index.next_parser_index;
            let index = scan_index(
                path,
                &lines,
                &metadata,
                format,
                session_id,
                Some(prior.index),
                clock,
            )?;
            let identity = Identity::capture(path, index.size, prior.identity.generation)?;
            check_snapshot(path, &metadata)?;
            let payload = Payload {
                identity,
                source_prefix_sha256: None,
                index,
            };
            publish_append(&sidecar, &payload, &checkpoint, cursor)?;
            return Ok(payload.index);
        }
    }
    let index = scan_index(path, &lines, &metadata, format, session_id, None, clock)?;
    let source_prefix_sha256 = if index.seek_mode == "byte" {
        Some(source_prefix(path, index.size)?)
    } else {
        None
    };
    let identity = Identity::capture(path, index.size, Uuid::new_v4().simple().to_string())?;
    check_snapshot(path, &metadata)?;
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
    path: &Path,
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
    if !payload.matches_snapshot(path, metadata, format, session_id, allow_append)? {
        return Ok(None);
    }
    check_snapshot(path, metadata)?;
    if checkpoint.journal_size > base_size && publish_base(sidecar, &payload).is_ok() {
        checkpoint.journal_size = 0;
    }
    Ok(Some((payload, checkpoint)))
}
