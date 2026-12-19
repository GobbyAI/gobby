//! Wire admission and the adapter-facing projection of validated hook data.

use std::fmt;

use serde_json::{Map, Value};

use crate::adapters::select;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Eq, PartialEq)]
pub enum EnvelopeError {
    InvalidObject,
    UnsupportedVersion,
    MissingHookType,
    MissingSource,
    UnsupportedSource,
}

impl fmt::Display for EnvelopeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidObject => "JSON object required",
            Self::UnsupportedVersion => "unsupported hook envelope schema_version",
            Self::MissingHookType => "hook_type required",
            Self::MissingSource => "source required",
            Self::UnsupportedSource => "unsupported hook source",
        })
    }
}

impl std::error::Error for EnvelopeError {}

#[derive(Debug)]
pub struct Envelope {
    pub hook_type: String,
    pub source: String,
    pub input_data: Value,
    pub critical: bool,
    pub enqueued_at: Option<String>,
    pub response_capability: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvelopeKey(String);

impl EnvelopeKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Envelope {
    pub fn parse(wire: &Value) -> Result<Self, EnvelopeError> {
        let wire = wire.as_object().ok_or(EnvelopeError::InvalidObject)?;
        let version = wire.get("schema_version").unwrap_or(&Value::Null);
        if version != &Value::Bool(true) && version.as_f64() != Some(f64::from(SCHEMA_VERSION)) {
            return Err(EnvelopeError::UnsupportedVersion);
        }
        let hook_type =
            nonempty_string(wire.get("hook_type")).ok_or(EnvelopeError::MissingHookType)?;
        let source = wire
            .get("source")
            .filter(|value| truthy(value))
            .ok_or(EnvelopeError::MissingSource)?;
        let source = source
            .as_str()
            .filter(|source| select(source).is_some())
            .ok_or(EnvelopeError::UnsupportedSource)?;
        let input_data = wire
            .get("input_data")
            .filter(|value| truthy(value))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        Ok(Self {
            hook_type: hook_type.to_owned(),
            source: source.to_owned(),
            input_data,
            critical: wire.get("critical").is_some_and(truthy),
            enqueued_at: nonempty_string(wire.get("enqueued_at")).map(str::to_owned),
            response_capability: wire
                .get("response_capability")
                .cloned()
                .unwrap_or(Value::Null),
        })
    }

    /// The adapter's view. Only the envelope header keys envelope operations. The
    /// payload's `source_event_id` is the delivery id: `live-<id>` for a live decision,
    /// else the envelope id (src/gobby/servers/routes/mcp/hooks.py:263, :387-390), else
    /// removed. The door refuses a live decision that also carries an envelope header.
    pub fn delivery(
        &self,
        admitted_header: Option<&str>,
        live_decision_id: Option<&str>,
        platform_session_id: Option<&str>,
    ) -> AdapterDelivery<'_> {
        let key = admitted_header
            .map(python_strip)
            .filter(|id| !id.is_empty())
            .map(|id| EnvelopeKey(id.to_owned()));
        let delivery_id = live_decision_id
            .filter(|live| !live.is_empty())
            .map(|live| format!("live-{live}"))
            .or_else(|| key.as_ref().map(|key| key.0.clone()));
        let mut input_data = self.input_data.clone();
        if let Some(data) = input_data.as_object_mut() {
            // Only admitted processing sets these keys.
            data.retain(|key, _| {
                !key.starts_with('_')
                    && !key.starts_with("canonical_")
                    && !matches!(
                        key.as_str(),
                        "original_tool_name"
                            | "tool_outcome"
                            | "tool_output_completeness"
                            | "tool_output_reference"
                            | "verification_execution_id"
                    )
            });
            if let Some(id) = delivery_id {
                data.insert("source_event_id".to_owned(), Value::String(id));
            } else {
                data.remove("source_event_id");
            }
        }
        AdapterDelivery {
            source: &self.source,
            hook_type: &self.hook_type,
            key,
            platform_session_id: platform_session_id
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            enqueued_at: self.enqueued_at.clone(),
            input_data,
        }
    }
}

#[derive(Debug)]
pub struct AdapterDelivery<'a> {
    pub source: &'a str,
    pub hook_type: &'a str,
    pub key: Option<EnvelopeKey>,
    pub platform_session_id: Option<String>,
    pub enqueued_at: Option<String>,
    pub input_data: Value,
}

pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

pub(crate) fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

pub(crate) fn python_strip(value: &str) -> &str {
    value.trim_matches(|character: char| {
        character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
    })
}
