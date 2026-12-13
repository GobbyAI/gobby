//! Bounded latest-turn selection from an admitted live transcript handle.

use gobby_sessions::transcripts::parser::TranscriptParser;
use serde::Serialize;
use serde_json::Value;

use super::{EvidenceReadUnavailable, TranscriptHandle};

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TurnBoundary {
    pub path: String,
    pub offset: u64,
    pub tail_sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TurnLine {
    pub byte_offset: u64,
    pub raw_line_no: usize,
    pub text: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TurnRead {
    pub lines: Vec<TurnLine>,
    pub boundary: Option<TurnBoundary>,
}

/// Return complete lines from the most recent prompt or the saved offset.
pub fn read_latest_turn(
    _handle: &mut dyn TranscriptHandle,
    _path: &str,
    _saved_boundary: Option<&Value>,
    _new_parser: impl FnMut() -> TranscriptParser,
) -> Result<TurnRead, EvidenceReadUnavailable> {
    Err(EvidenceReadUnavailable)
}

#[cfg(test)]
mod tests;
