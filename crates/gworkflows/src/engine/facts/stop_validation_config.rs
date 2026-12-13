//! Resolve typed validation settings for stop analysis.

use gobby_runtime::classifier::ValidationDetectionConfig;
use serde_json::{Map, Value};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct StopValidationConfigError {
    pub(super) field: &'static str,
}

pub(super) fn resolve_stop_validation_config(
    base: &ValidationDetectionConfig,
    _metadata: Option<&Map<String, Value>>,
) -> Result<ValidationDetectionConfig, StopValidationConfigError> {
    Ok(base.clone())
}

#[cfg(test)]
#[path = "stop_validation_config_tests.rs"]
mod tests;
