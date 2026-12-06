//! Normalized records from stored open tool errors.

use serde::Serialize;
use serde_json::{Value, json};

/// One normalized open tool error in the stored wire format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenToolError {
    pub error_id: String,
    pub tool: String,
    pub target_key: String,
    pub error: String,
    pub first_at: String,
    pub last_at: String,
    pub count: u32,
}

impl OpenToolError {
    /// Return the record as a JSON object.
    pub fn to_json(&self) -> Value {
        json!(self)
    }
}

/// Normalize stored open tool error state for readers.
pub fn normalize_open_tool_error_records(_raw: &Value) -> Vec<OpenToolError> {
    Vec::new()
}
