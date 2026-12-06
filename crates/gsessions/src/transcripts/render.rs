use serde::Serialize;
use serde_json::Value;

use super::parser::CliFormat;
use super::protocol::{TokenUsage, TranscriptRecord};

#[derive(Debug, PartialEq, Serialize)]
pub struct RenderedBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub content: Value,
    pub tool_calls: Option<Vec<Value>>,
    pub tool_name: Option<String>,
    pub server_name: Option<String>,
    pub source: Option<String>,
    pub raw: Option<Value>,
    pub source_line: Option<usize>,
    pub block_type: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct RenderedMessage {
    pub id: String,
    pub role: String,
    pub timestamp: String,
    pub content: String,
    pub content_blocks: Vec<RenderedBlock>,
    pub model: Option<String>,
    pub usage: Option<TokenUsage>,
}

#[derive(Default)]
pub struct RenderState {
    _unavailable: (),
}

pub fn render_transcript(
    _format: CliFormat,
    _session_id: &str,
    _records: &[TranscriptRecord],
) -> Vec<RenderedMessage> {
    Vec::new()
}

impl RenderState {
    pub fn append(
        &mut self,
        _format: CliFormat,
        _session_id: &str,
        _records: &[TranscriptRecord],
    ) -> Vec<RenderedMessage> {
        Vec::new()
    }

    pub fn finish(self) -> Option<RenderedMessage> {
        None
    }
}
