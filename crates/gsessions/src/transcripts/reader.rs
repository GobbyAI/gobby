use std::io;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use super::parser::CliFormat;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TranscriptCounts {
    pub raw_record_count: usize,
    pub parsed_message_count: usize,
    pub detected_source: Option<String>,
    pub unparseable: bool,
}

pub fn strict_live_counts(
    _path: &Path,
    _stored_source: Option<&str>,
    _session_id: &str,
) -> TranscriptCounts {
    TranscriptCounts::default()
}

pub fn read_flat(
    _path: &Path,
    _format: CliFormat,
    _session_id: &str,
    _limit: usize,
) -> io::Result<Vec<Value>> {
    Err(io::ErrorKind::Unsupported.into())
}

#[derive(Debug, Serialize)]
pub struct SummaryRecords {
    pub records: Vec<Value>,
    pub truncated: bool,
    pub partial: bool,
}

pub fn read_summary(_path: &Path, _max_records: usize) -> io::Result<SummaryRecords> {
    Err(io::ErrorKind::Unsupported.into())
}
