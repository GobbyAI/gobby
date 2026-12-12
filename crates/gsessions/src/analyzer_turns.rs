//! Provider transcript records projected into analyzer turns.

use serde_json::Value;

use crate::transcripts::parser::CliFormat;

pub fn analyzer_turns(_format: CliFormat, _records: &[Value]) -> Vec<Value> {
    Vec::new()
}
