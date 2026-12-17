//! Native process checks before managed-binary promotion.

use std::path::Path;
use std::time::SystemTime;
#[cfg(test)]
use std::{process::Command, time::Duration};

use super::ReleaseIdentity;

#[cfg(test)]
mod tests;

/// Inputs for read-only release admission before staging.
pub struct AdmissionRequest<'a> {
    pub name: &'a str,
    pub candidate: &'a Path,
    pub bin_dir: &'a Path,
    pub workspace: bool,
    pub source_identity: Option<&'a str>,
    pub hold_token: Option<&'a str>,
    pub now: SystemTime,
}

/// Check the reported version, promotion hold and release identity.
pub fn admit_binary_release(_request: AdmissionRequest<'_>) -> Result<ReleaseIdentity, String> {
    Err("native release admission unavailable".into())
}

/// Read the reported numeric version with a bounded native process probe.
pub fn probe_native_version(_binary: &Path) -> Option<String> {
    None
}

#[cfg(test)]
fn probe_native_version_within(_binary: &Path, _timeout: Duration) -> Option<String> {
    None
}

#[cfg(test)]
fn admit_with(
    _request: AdmissionRequest<'_>,
    _probe: impl Fn(&Path) -> Option<String>,
    _same_legacy: impl FnOnce(&Path, &Path) -> bool,
) -> Result<ReleaseIdentity, String> {
    Err("native release admission unavailable".into())
}

#[cfg(test)]
fn same_legacy_executable_with(
    _scratch_parent: &Path,
    _candidate: &Path,
    _installed: &Path,
    _run: impl FnMut(&mut Command) -> bool,
) -> bool {
    false
}
