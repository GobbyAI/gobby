use std::io;
use std::path::Path;

use super::parser::CliFormat;

#[derive(Debug, PartialEq, Eq)]
pub struct TranscriptIndex {
    pub raw_record_count: usize,
    pub parsed_message_count: usize,
    pub total_groups: usize,
    pub next_raw_line_no: usize,
    pub next_parser_index: usize,
}

pub fn build_index(
    _path: &Path,
    _format: CliFormat,
    _session_id: &str,
) -> io::Result<TranscriptIndex> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn get_or_build_index(
    _path: &Path,
    _cache_dir: &Path,
    _format: CliFormat,
    _session_id: &str,
) -> io::Result<TranscriptIndex> {
    Err(io::ErrorKind::Unsupported.into())
}
