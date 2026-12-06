use serde::Serialize;

use super::parser::CliFormat;
use super::protocol::TranscriptRecord;

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct MessageStats {
    pub message_count: usize,
    pub turn_count: usize,
    pub tool_call_count: usize,
    pub last_assistant_content: Option<String>,
}

pub fn compute_message_stats(_format: CliFormat, _records: &[TranscriptRecord]) -> MessageStats {
    MessageStats::default()
}
