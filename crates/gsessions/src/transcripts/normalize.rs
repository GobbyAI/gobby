use super::parser::CliFormat;
use super::protocol::TranscriptRecord;

pub fn normalize_transcript_records(
    _format: CliFormat,
    _records: Vec<TranscriptRecord>,
) -> Vec<TranscriptRecord> {
    Vec::new()
}
