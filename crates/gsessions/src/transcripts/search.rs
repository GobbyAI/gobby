use serde::Serialize;

use super::{parser::CliFormat, protocol::TranscriptRecord, render::RenderedMessage};

#[derive(Debug, Serialize)]
pub struct SearchMatch {
    pub session_id: String,
    pub message: RenderedMessage,
    pub snippet: String,
}

pub fn search_messages(
    _format: CliFormat,
    _session_id: &str,
    _records: &[TranscriptRecord],
    _query: &str,
    _limit: usize,
    _full_content: bool,
) -> Vec<SearchMatch> {
    Vec::new()
}
