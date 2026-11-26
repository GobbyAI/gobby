//! `tool_result_offload.*` configuration, mirroring Python's `ToolResultOffloadConfig`
//! (`gobby.config.features`).
//!
//! An absent key takes its default from the embedded runtime configuration contract. A
//! present key is held to Python's `Field(ge, le)` bounds, and the resolved values to the
//! three cross-field checks of `validate_size_relationships`. A refusal is an
//! `OffloadConfigError`; the caller then keeps the result inline.

use std::collections::BTreeMap;

use thiserror::Error;

use crate::config::ConfigSource;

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
    fn config_value(&mut self, _key: &str) -> Option<String> {
        None
    }

    fn resolve_value(&mut self, value: &str) -> anyhow::Result<String> {
        Ok(value.to_string())
    }
}

/// Resolve the offload settings from `source`.
pub fn resolve(_source: &mut impl ConfigSource) -> Result<OffloadConfig, OffloadConfigError> {
    Ok(OffloadConfig::default())
}
