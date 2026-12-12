use gobby_core::admission::py_strip;
use gobby_core::casefold::casefold;
use serde::Serialize;

use super::render::render_transcript;
use super::{parser::CliFormat, protocol::TranscriptRecord, render::RenderedMessage};

#[derive(Debug, Serialize)]
pub struct SearchMatch {
    pub session_id: String,
    pub message: RenderedMessage,
    pub snippet: String,
}

pub fn search_messages(
    format: CliFormat,
    session_id: &str,
    records: &[TranscriptRecord],
    query: &str,
    limit: usize,
    _full_content: bool,
) -> Vec<SearchMatch> {
    if limit == 0 || query.is_empty() {
        return Vec::new();
    }
    let needle = casefold(query);
    let needle_len = needle.chars().count();
    render_transcript(format, session_id, records)
        .into_iter()
        .filter_map(|message| {
            let text = std::iter::once(message.content.as_str())
                .chain(
                    message
                        .content_blocks
                        .iter()
                        .filter(|block| matches!(block.kind.as_str(), "text" | "thinking"))
                        .filter_map(|block| block.content.as_str()),
                )
                .collect::<Vec<_>>()
                .join("\n");
            let folded = casefold(&text);
            let byte = folded.find(&needle)?;
            let index = folded[..byte].chars().count();
            Some(SearchMatch {
                session_id: session_id.into(),
                message,
                snippet: snippet(&text, index, needle_len),
            })
        })
        .take(limit)
        .collect()
}

fn snippet(text: &str, index: usize, needle_len: usize) -> String {
    const RADIUS: usize = 80;
    let start = index.saturating_sub(RADIUS);
    let end = index.saturating_add(needle_len).saturating_add(RADIUS);
    let mut chars = text.char_indices();
    let start_byte = chars.nth(start).map_or(text.len(), |(offset, _)| offset);
    let end_byte = chars
        .nth(end - start - 1)
        .map_or(text.len(), |(offset, _)| offset);
    let mut result = String::new();
    if start > 0 {
        result.push_str("... ");
    }
    result.push_str(py_strip(&text[start_byte..end_byte]));
    if end_byte < text.len() {
        result.push_str(" ...");
    }
    result
}
