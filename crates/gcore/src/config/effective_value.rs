//! Effective non-secret configuration values from one captured revision.

use std::collections::BTreeMap;

use serde_json::Value;
use thiserror::Error;

use super::resolve::contains_secret_marker;
use super::runtime_contract::{ValuePolicy, exact_key_default, value_policy};

/// One `config_store` row. It has no `Debug`, so a secret-marked value cannot be logged.
#[derive(Clone)]
pub struct CapturedConfigRow {
    pub key: String,
    /// The stored JSON text.
    pub value: String,
    pub is_secret: bool,
    pub revision: i64,
}

/// `config_state.revision` and the `config_store` rows of the same database snapshot.
/// A key without a row counts as not stored, so `rows` holds every stored row of the keys
/// that will be classified.
#[derive(Clone)]
pub struct CapturedConfig {
    pub revision: i64,
    pub rows: Vec<CapturedConfigRow>,
}

/// What one key is worth at the captured revision.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectiveValue {
    /// A stored non-secret value and its row's revision.
    Override { value: Value, revision: i64 },
    /// No stored row: the config model's declared default.
    Default(Value),
    /// No value to give: a secret-bearing row, an unregistered key, or an absent key with
    /// no declared default.
    Unavailable,
}

/// A capture that cannot be classified. No message quotes a stored value.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EffectiveValueError {
    #[error("configuration revision {captured} was captured, expected {expected}")]
    RevisionMismatch { expected: i64, captured: i64 },
    #[error(
        "configuration row {key:?} revision {revision} is outside captured revision {captured}"
    )]
    TornRow {
        key: String,
        revision: i64,
        captured: i64,
    },
    #[error("invalid JSON for configuration key {key:?}")]
    InvalidJson { key: String },
}

/// Classifies each of `keys` in `captured`, which must be at `expected_revision`.
pub fn classify_effective_values(
    captured: &CapturedConfig,
    expected_revision: i64,
    keys: &[&str],
) -> Result<BTreeMap<String, EffectiveValue>, EffectiveValueError> {
    if captured.revision != expected_revision {
        return Err(EffectiveValueError::RevisionMismatch {
            expected: expected_revision,
            captured: captured.revision,
        });
    }
    if let Some(torn) = captured
        .rows
        .iter()
        .find(|row| !(0..=captured.revision).contains(&row.revision))
    {
        return Err(EffectiveValueError::TornRow {
            key: torn.key.clone(),
            revision: torn.revision,
            captured: captured.revision,
        });
    }
    keys.iter()
        .map(|key| {
            let value = match captured.rows.iter().find(|row| row.key == *key) {
                Some(row) => stored_value(row)?,
                None => exact_key_default(key)
                    .cloned()
                    .map_or(EffectiveValue::Unavailable, EffectiveValue::Default),
            };
            Ok(((*key).to_string(), value))
        })
        .collect()
}

/// The row's flag and the contract must both call it non-secret, and no marker may be
/// embedded in the value.
fn stored_value(row: &CapturedConfigRow) -> Result<EffectiveValue, EffectiveValueError> {
    if row.is_secret || value_policy(&row.key) != Some(ValuePolicy::Plain) {
        return Ok(EffectiveValue::Unavailable);
    }
    let value: Value =
        serde_json::from_str(&row.value).map_err(|_| EffectiveValueError::InvalidJson {
            key: row.key.clone(),
        })?;
    // Checked after decoding: the stored text may escape the marker.
    if contains_secret_marker(&value.to_string()) {
        return Ok(EffectiveValue::Unavailable);
    }
    Ok(EffectiveValue::Override {
        value,
        revision: row.revision,
    })
}
