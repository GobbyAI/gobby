//! Pure transcript sections and source hashing for summaries.

use serde_json::Value;

use crate::transcripts::parser::CliFormat;

pub struct TranscriptSections {
    pub transcript_summary: String,
    pub last_messages: String,
}

pub fn transcript_sections(_format: CliFormat, _records: &[Value]) -> TranscriptSections {
    TranscriptSections {
        transcript_summary: String::new(),
        last_messages: String::new(),
    }
}

pub fn source_context_hash(
    _last_assistant_content: Option<&str>,
    _prompt_template: &str,
    _summary_context: &Value,
) -> String {
    String::new()
}
