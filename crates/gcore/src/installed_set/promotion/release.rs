use std::io;
use std::path::Path;

#[cfg(test)]
mod tests;

#[derive(Debug, Eq, PartialEq)]
pub struct ReleaseIdentity {
    pub version: String,
    pub source_identity: String,
    pub artifact_sha256: String,
}

pub fn check_binary_release(
    _name: &str,
    _candidate: &Path,
    _bin_dir: &Path,
    _workspace: bool,
    _source_identity: Option<&str>,
    _probe_version: impl Fn(&Path) -> Option<String>,
    _same_legacy_executable: impl FnOnce(&Path, &Path) -> bool,
) -> Result<ReleaseIdentity, String> {
    Err("release identity admission unavailable".into())
}

pub fn write_release_identity(
    _bin_dir: &Path,
    _name: &str,
    _identity: &ReleaseIdentity,
) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
