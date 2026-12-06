use std::io;
use std::path::Path;

use super::index::TranscriptIndex;
use super::parser::CliFormat;

pub fn load_index_sidecar(
    _path: &Path,
    _cache_dir: &Path,
    _format: CliFormat,
    _session_id: &str,
) -> io::Result<Option<TranscriptIndex>> {
    Ok(None)
}
