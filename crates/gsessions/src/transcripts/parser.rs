use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::protocol::{ParseEvent, ParsedAdjustment, TranscriptRecord};

#[derive(Clone, Copy)]
pub enum CliFormat {
    Claude,
    Codex,
    Droid,
    Grok,
    Agy,
}

pub struct TranscriptParser {
    _private: (),
}

impl TranscriptParser {
    pub fn new(
        _format: CliFormat,
        _session_id: Option<&str>,
        _transcript_path: Option<&Path>,
        _clock: impl Fn() -> DateTime<Utc> + Send + 'static,
    ) -> Self {
        Self { _private: () }
    }

    pub fn parse_lines(&mut self, _text: &str, _start_index: usize) -> Vec<TranscriptRecord> {
        Vec::new()
    }

    pub fn parse_events(&mut self, _text: &str, _start_index: usize) -> Vec<ParseEvent> {
        Vec::new()
    }

    pub fn finalize(&mut self) -> Vec<ParsedAdjustment> {
        Vec::new()
    }

    pub fn snapshot_state(&self) -> Value {
        Value::Null
    }

    pub fn hydrate_state(&mut self, _state: &Value) {}
}
