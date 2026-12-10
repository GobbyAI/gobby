//! The sandboxed run's cargo launcher (`src/gobby/agents/sandbox_cargo.py`). A run whose
//! search path has `cargo` gets a read-only `cargo-bin/cargo` shim that execs the bundled
//! runner under the verified node, so cross-checkout builds land below the run's writable
//! target grant, plus a bash and zsh startup overlay that puts the shim back on `PATH`
//! after noninteractive startup files.

use std::{
    collections::BTreeMap,
    fmt, io,
    path::{Path, PathBuf},
};

/// The runner the shim execs, byte for byte the Python asset.
pub(super) const CARGO_RUNNER: &[u8] =
    include_bytes!("../../../../../../src/gobby/agents/sandbox_cargo_runner.mjs");

/// What one launch preparation reads.
pub(super) struct CargoLaunch<'a> {
    /// The run's private assets directory.
    pub assets: &'a Path,
    /// The verified node executable, spelled absolutely.
    pub node: &'a Path,
    /// The run's workspace checkout.
    pub workspace: &'a Path,
    /// The run's writable cargo target directory.
    pub target: &'a Path,
    /// The launch env so far, which a resumed run may carry from its predecessor.
    pub env: &'a BTreeMap<String, String>,
}

/// Why a launch cannot get its cargo shim.
#[derive(Debug)]
pub(super) enum CargoLaunchError {
    /// Python's `ValueError`: the node spelling is relative.
    RelativeNode(PathBuf),
    /// Writing the runner, shim or startup overlay failed.
    Io(io::Error),
}

impl fmt::Display for CargoLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RelativeNode(_) => {
                f.write_str("Node.js executable must have an absolute PATH spelling")
            }
            Self::Io(error) => write!(f, "cargo launcher could not be written: {error}"),
        }
    }
}

/// `sandbox_cargo_environment`: the env values that route the run's cargo through the shim,
/// or none when the search path has no cargo.
pub(super) fn sandbox_cargo_environment(
    _launch: &CargoLaunch<'_>,
) -> Result<BTreeMap<String, String>, CargoLaunchError> {
    // Red stub: inert until the green ports the launcher.
    Ok(BTreeMap::new())
}

#[cfg(test)]
#[path = "cargo/tests.rs"]
mod tests;
