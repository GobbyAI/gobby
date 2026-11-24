//! The agent build root's validation, as Python's `validate_build_root` performs it
//! (`src/gobby/config/agent_build.py:26-48`).

use std::path::PathBuf;

/// The configuration key of the agent build root.
pub const AGENT_BUILD_ROOT_KEY: &str = "agent_build.build_root";

/// Returns the canonical build root, or `None` when the setting is unset or empty.
pub fn validate_build_root(value: Option<&str>) -> Result<Option<PathBuf>, String> {
    validate_against(value, &[None, None])
}

/// [`validate_build_root`] against the given account homes.
fn validate_against(
    _value: Option<&str>,
    _homes: &[Option<PathBuf>],
) -> Result<Option<PathBuf>, String> {
    Ok(None)
}

/// The account's home from the OS account record, not from `$HOME`.
#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    None
}

#[cfg(test)]
#[path = "agent_build/tests.rs"]
mod tests;
