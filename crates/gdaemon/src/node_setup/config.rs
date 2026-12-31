//! Resolve node setup limits from effective values and native defaults.

use std::num::NonZeroU64;
use std::time::Duration;

use gobby_core::config::exact_key_default;
use serde_json::{Map, Value};
use thiserror::Error;

pub const SERVICE_COMMAND_TIMEOUT_KEY: &str = "node.service_command_timeout_seconds";

#[derive(Debug, Error)]
pub enum NodeSetupConfigError {
    #[error("node setup configuration {key} has no registered default")]
    MissingDefault { key: String },
    #[error("node setup configuration {key} must be a positive integer")]
    InvalidValue { key: String },
}

/// Read a positive limit from a trusted effective snapshot or the native registry.
/// Before enrollment, pass `None` to use the registered default.
pub fn positive_limit(
    active_values: Option<&Map<String, Value>>,
    key: &str,
) -> Result<NonZeroU64, NodeSetupConfigError> {
    let value = active_values
        .and_then(|values| values.get(key))
        .or_else(|| exact_key_default(key))
        .ok_or_else(|| NodeSetupConfigError::MissingDefault {
            key: key.to_owned(),
        })?;
    value
        .as_u64()
        .and_then(NonZeroU64::new)
        .ok_or_else(|| NodeSetupConfigError::InvalidValue {
            key: key.to_owned(),
        })
}

/// Maximum time for one OS service manager command.
pub fn service_command_timeout(
    active_values: Option<&Map<String, Value>>,
) -> Result<Duration, NodeSetupConfigError> {
    positive_limit(active_values, SERVICE_COMMAND_TIMEOUT_KEY)
        .map(|seconds| Duration::from_secs(seconds.get()))
}

#[cfg(test)]
mod tests;
