//! Source ancestry admission for retained binary restores.

use std::path::Path;

use serde_json::{Map, Value};

#[cfg(test)]
pub(super) mod tests;

pub(super) fn check_runner_cut(
    _checkout: &Path,
    _generation: &str,
    _records: &Map<String, Value>,
    _selected: &[&str],
) -> Result<(), String> {
    Ok(())
}
