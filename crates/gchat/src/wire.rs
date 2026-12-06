//! JSON response types for conversation history.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use uuid::Uuid;

/// An ordered history page and the maximum sequence in the whole conversation.
#[derive(Debug, Serialize)]
pub struct HistoryPage {
    pub messages: Vec<HistoryMessage>,
    pub max_seq: i32,
}

/// One stored chat message in the history response.
#[derive(Debug, Serialize)]
pub struct HistoryMessage {
    pub id: Uuid,
    pub conversation_id: String,
    pub role: String,
    pub content: String,
    pub seq: i32,
    #[serde(serialize_with = "serialize_timestamp")]
    pub created_at: DateTime<Utc>,
    #[serde(flatten)]
    pub optional: OptionalFields,
}

/// Decoded JSONB fields. An absent field is omitted even when an inner JSON null is present elsewhere.
#[derive(Debug, Serialize)]
pub struct OptionalFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_blocks: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

/// Apply the Python hub loader and history decoder semantics to the stored values.
pub fn decode_optional_fields(
    tool_calls: Option<Value>,
    content_blocks: Option<Value>,
    metadata: Option<Value>,
) -> OptionalFields {
    OptionalFields {
        tool_calls: decode(tool_calls, || Value::Array(Vec::new())),
        content_blocks: decode(content_blocks, || Value::Array(Vec::new())),
        metadata: decode(metadata, || Value::Object(Map::new())),
    }
}

fn decode(value: Option<Value>, fallback: impl FnOnce() -> Value) -> Option<Value> {
    match value? {
        Value::Null | Value::Bool(false) => None,
        Value::Number(number) if number.as_f64() == Some(0.0) => None,
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(serde_json::from_str(&text).unwrap_or_else(|_| fallback())),
        container @ (Value::Array(_) | Value::Object(_)) => Some(container),
        Value::Bool(true) | Value::Number(_) => Some(fallback()),
    }
}

fn serialize_timestamp<S: Serializer>(
    value: &DateTime<Utc>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let precision = if value.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    serializer.serialize_str(&value.to_rfc3339_opts(precision, true))
}
