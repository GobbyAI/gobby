//! Release fingerprints for Cargo workspaces.

use std::path::Path;

#[cfg(test)]
mod tests;

/// Hash a managed binary's workspace source and its reachable lockfile entries.
pub fn workspace_source_identity(_root: &Path, _name: &str) -> Result<String, String> {
    Err("automatic workspace fingerprint unavailable".into())
}
