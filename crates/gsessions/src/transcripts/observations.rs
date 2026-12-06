use serde::Serialize;
use serde_json::Value;

use super::protocol::TranscriptRecord;

#[derive(Debug, Serialize)]
pub struct TranscriptObservation {
    pub source: String,
    pub kind: String,
    pub name: String,
    pub server_name: String,
    pub tool_type: String,
    pub source_ref: String,
    pub source_line: usize,
    pub sample_keys: Vec<String>,
    pub sample_hash: String,
    pub sample: Value,
}

pub fn collect_observations(
    _session_id: Option<&str>,
    _source: &str,
    _records: &[TranscriptRecord],
) -> Vec<TranscriptObservation> {
    Vec::new()
}
