//! `tool_result_offload.*` configuration, mirroring Python's `ToolResultOffloadConfig`
//! (`gobby.config.features`).
//!
//! An absent key takes its default from the embedded runtime configuration contract. A
//! present key is coerced as pydantic's lax mode coerces it ([`lax`]), then held to Python's
//! `Field(ge, le)` bounds, and the resolved values to the three cross-field checks of
//! `validate_size_relationships`. A refusal is an `OffloadConfigError`; the caller then keeps
//! the result inline.

mod lax;

use std::collections::BTreeMap;

use serde_json::Value;
use thiserror::Error;

use crate::config::{ConfigSource, exact_key_default};

/// Prefix of every key `resolve` reads.
pub const KEY_PREFIX: &str = "tool_result_offload.";

/// Resolved `tool_result_offload` settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OffloadConfig {
    pub enabled: bool,
    pub threshold_chars: usize,
    pub max_envelope_chars: usize,
    pub preview_chars: usize,
    pub chunk_chars: usize,
    pub max_stored_chars: usize,
    pub intent_match_limit: usize,
    pub retention_days: u32,
    pub exempt_tools: Vec<String>,
}

/// Why a `tool_result_offload` configuration was refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OffloadConfigError {
    /// A present value does not decode as the key's type.
    #[error("{key} has an invalid value: {value}")]
    Invalid { key: String, value: String },
    /// An absent key whose default the embedded runtime contract does not record.
    #[error("{key} is unset and the runtime contract records no default for it")]
    MissingDefault { key: String },
    /// A present integer lies outside Python's `ge`/`le` bounds.
    #[error("{key}={value} is outside {min}..={max}")]
    OutOfBounds {
        key: String,
        value: i64,
        min: i64,
        max: i64,
    },
    /// `max_envelope_chars >= threshold_chars`.
    #[error("max_envelope_chars must be less than threshold_chars")]
    EnvelopeNotBelowThreshold {
        max_envelope_chars: usize,
        threshold_chars: usize,
    },
    /// `preview_chars > max_envelope_chars`.
    #[error("preview_chars cannot exceed max_envelope_chars")]
    PreviewExceedsEnvelope {
        preview_chars: usize,
        max_envelope_chars: usize,
    },
    /// `max_stored_chars < threshold_chars`.
    #[error("max_stored_chars cannot be less than threshold_chars")]
    StoredBelowThreshold {
        max_stored_chars: usize,
        threshold_chars: usize,
    },
}

/// A config source over stored `config_store` rows: key to the row's JSON-encoded value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MapConfigSource(BTreeMap<String, String>);

impl MapConfigSource {
    /// A source over `values`, each a JSON-encoded `config_store` value.
    pub fn new(values: BTreeMap<String, String>) -> Self {
        Self(values)
    }
}

impl ConfigSource for MapConfigSource {
    fn config_value(&mut self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }

    fn resolve_value(&mut self, value: &str) -> anyhow::Result<String> {
        Ok(value.to_string())
    }
}

/// The nine raw values, each the stored value or the contract default, in field order.
struct RawValues {
    enabled: Value,
    threshold_chars: Value,
    max_envelope_chars: Value,
    preview_chars: Value,
    chunk_chars: Value,
    max_stored_chars: Value,
    intent_match_limit: Value,
    retention_days: Value,
    exempt_tools: Value,
}

/// Resolve the offload settings from `source`.
///
/// Every one of the nine keys is read exactly once and decoded as JSON (an undecodable
/// stored value is refused first), then the field types and bounds are checked in
/// declaration order (Python validates fields before its model validator), then the three
/// cross-field relationships in Python's order. Types follow pydantic's lax Python mode: an
/// integer field also takes a boolean, a whole float or an integer string, and `enabled` the
/// numbers 0 and 1 or one of pydantic's words; `exempt_tools` takes only an array of strings,
/// as in Python. A refusal is logged at warn level.
pub fn resolve(source: &mut impl ConfigSource) -> Result<OffloadConfig, OffloadConfigError> {
    let resolved = read_raw(source).and_then(|raw| validate(&raw));
    if let Err(error) = &resolved {
        log::warn!("refusing tool_result_offload configuration: {error}");
    }
    resolved
}

fn read_raw(source: &mut impl ConfigSource) -> Result<RawValues, OffloadConfigError> {
    // Read all nine keys before any refusal so the read set never depends on the values.
    let mut read = |field: &str| {
        let key = format!("{KEY_PREFIX}{field}");
        let stored = source.config_value(&key);
        (key, stored)
    };
    let [
        enabled,
        threshold_chars,
        max_envelope_chars,
        preview_chars,
        chunk_chars,
        max_stored_chars,
        intent_match_limit,
        retention_days,
        exempt_tools,
    ] = [
        read("enabled"),
        read("threshold_chars"),
        read("max_envelope_chars"),
        read("preview_chars"),
        read("chunk_chars"),
        read("max_stored_chars"),
        read("intent_match_limit"),
        read("retention_days"),
        read("exempt_tools"),
    ];
    Ok(RawValues {
        enabled: decode(enabled)?,
        threshold_chars: decode(threshold_chars)?,
        max_envelope_chars: decode(max_envelope_chars)?,
        preview_chars: decode(preview_chars)?,
        chunk_chars: decode(chunk_chars)?,
        max_stored_chars: decode(max_stored_chars)?,
        intent_match_limit: decode(intent_match_limit)?,
        retention_days: decode(retention_days)?,
        exempt_tools: decode(exempt_tools)?,
    })
}

/// The JSON value stored under `key`, or the contract default when nothing is stored.
fn decode((key, stored): (String, Option<String>)) -> Result<Value, OffloadConfigError> {
    match stored {
        Some(text) => serde_json::from_str(&text)
            .map_err(|_| OffloadConfigError::Invalid { key, value: text }),
        None => exact_key_default(&key)
            .cloned()
            .ok_or(OffloadConfigError::MissingDefault { key }),
    }
}

fn validate(raw: &RawValues) -> Result<OffloadConfig, OffloadConfigError> {
    let config = OffloadConfig {
        enabled: boolean("enabled", &raw.enabled)?,
        threshold_chars: bounded("threshold_chars", &raw.threshold_chars, 1_000, 10_000_000)?,
        max_envelope_chars: bounded(
            "max_envelope_chars",
            &raw.max_envelope_chars,
            2_000,
            1_000_000,
        )?,
        preview_chars: bounded("preview_chars", &raw.preview_chars, 0, 1_000_000)?,
        chunk_chars: bounded("chunk_chars", &raw.chunk_chars, 200, 100_000)?,
        max_stored_chars: bounded(
            "max_stored_chars",
            &raw.max_stored_chars,
            10_000,
            100_000_000,
        )?,
        intent_match_limit: bounded("intent_match_limit", &raw.intent_match_limit, 0, 50)?,
        retention_days: bounded("retention_days", &raw.retention_days, 1, 3_650)?,
        exempt_tools: strings("exempt_tools", &raw.exempt_tools)?,
    };
    if config.max_envelope_chars >= config.threshold_chars {
        return Err(OffloadConfigError::EnvelopeNotBelowThreshold {
            max_envelope_chars: config.max_envelope_chars,
            threshold_chars: config.threshold_chars,
        });
    }
    if config.preview_chars > config.max_envelope_chars {
        return Err(OffloadConfigError::PreviewExceedsEnvelope {
            preview_chars: config.preview_chars,
            max_envelope_chars: config.max_envelope_chars,
        });
    }
    if config.max_stored_chars < config.threshold_chars {
        return Err(OffloadConfigError::StoredBelowThreshold {
            max_stored_chars: config.max_stored_chars,
            threshold_chars: config.threshold_chars,
        });
    }
    Ok(config)
}

fn invalid(field: &str, value: &Value) -> OffloadConfigError {
    OffloadConfigError::Invalid {
        key: format!("{KEY_PREFIX}{field}"),
        value: value.to_string(),
    }
}

fn boolean(field: &str, value: &Value) -> Result<bool, OffloadConfigError> {
    lax::boolean(value).ok_or_else(|| invalid(field, value))
}

/// A lax integer held to `min..=max` (both non-negative), converted to the field's type.
fn bounded<T: TryFrom<i64>>(
    field: &str,
    value: &Value,
    min: i64,
    max: i64,
) -> Result<T, OffloadConfigError> {
    let number = lax::int(value).ok_or_else(|| invalid(field, value))?;
    if !(min..=max).contains(&number) {
        return Err(OffloadConfigError::OutOfBounds {
            key: format!("{KEY_PREFIX}{field}"),
            value: number,
            min,
            max,
        });
    }
    T::try_from(number).map_err(|_| invalid(field, value))
}

fn strings(field: &str, value: &Value) -> Result<Vec<String>, OffloadConfigError> {
    value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| invalid(field, value))
}
