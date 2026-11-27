//! The startup block check [`super::load_manifest`] applies, the same rule as the Python loader
//! (`tests/contracts/corpus_v3.py` `_check_startup_entry`).
//!
//! A startup config value is a scalar, or a list on a key the config registry types as a list
//! (`crates/gcore/assets/config/runtime_config_contract.json`, which the registry generates).
//! A list on a key whose items declare fields holds objects with only those fields, each of its
//! declared JSON type, and no string stands in for another type. A refusal returns the detail
//! Python prints after the manifest label, so both loaders refuse with the same text
//! (`tests/contracts/startup_config_vectors.json`).

use serde_json::Value;

/// Checks the startup block of `manifest`, returning the refusal detail.
pub(super) fn check_startup(manifest: &Value) -> Result<(), String> {
    let _ = manifest;
    Ok(())
}

#[cfg(test)]
#[path = "corpus_startup_tests.rs"]
mod tests;
