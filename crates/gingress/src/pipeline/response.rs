//! Manager-owned response diagnostics.

use gobby_core::telemetry::Telemetry;

use crate::adapters::degradation::AdapterDegradation;

#[cfg(test)]
mod tests;

/// Record one adapter translation diagnostic.
pub fn record_adapter_degradation(_telemetry: &Telemetry, _degradation: AdapterDegradation<'_>) {}
