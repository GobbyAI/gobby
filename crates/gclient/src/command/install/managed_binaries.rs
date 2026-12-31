use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct VerifiedHelper {
    pub name: &'static str,
    pub path: PathBuf,
    pub version: String,
}

pub(super) fn verify_homebrew_helpers(
    _bin_dir: &Path,
    _find_on_path: impl FnMut(&str) -> Option<PathBuf>,
    _probe_version: impl FnMut(&Path) -> Option<String>,
) -> Result<Vec<VerifiedHelper>, String> {
    Err("Homebrew helper verification is unavailable".to_owned())
}
