use std::fs::Metadata;
use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use gobby_core::durable_file::exclusive_lock_file;
use uuid::Uuid;

use super::gzip_seek::{DEFAULT_BLOCK_SIZE, ensure_gzip_block_index};
use super::index::{TranscriptIndex, check_snapshot, mtime_ns, scan_index};
use super::index_journal::{load, publish_append, publish_base};
use super::index_resume::can_resume;
use super::index_sidecar_codec::{
    Checkpoint, Identity, Payload, append_suffix, sidecar_path, source_prefix,
};
use super::parser::CliFormat;
use super::raw_read::open_regular_io;
use super::reader::LineSource;

pub fn load_index_sidecar(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
) -> io::Result<Option<TranscriptIndex>> {
    let sidecar = sidecar_path(path, cache_dir)?;
    if !sidecar.try_exists()? {
        return Ok(None);
    }
    let _guard = exclusive_lock_file(&append_suffix(&sidecar, ".lock"))?;
    let metadata = open_regular_io(path)?.metadata()?;
    let loaded = load_matching(&sidecar, path, &metadata, format, session_id, false)?;
    Ok(loaded.map(|(payload, _)| payload.index))
}

pub(super) fn get_or_build(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
    clock: impl Fn() -> DateTime<Utc> + Send + 'static,
) -> io::Result<TranscriptIndex> {
    let sidecar = sidecar_path(path, cache_dir)?;
    let _guard = exclusive_lock_file(&append_suffix(&sidecar, ".lock"))?;
    let (mut lines, mut metadata) = LineSource::open(path)?;
    if matches!(lines, LineSource::Archive(None)) {
        ensure_gzip_block_index(path, DEFAULT_BLOCK_SIZE)?;
        (lines, metadata) = LineSource::open(path)?;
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
