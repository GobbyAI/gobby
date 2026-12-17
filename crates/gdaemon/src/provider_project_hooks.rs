use std::fmt;
use std::path::{Path, PathBuf};

/// Explicit installation inputs supplied by the native installer.
pub struct InstallPaths<'a> {
    pub assets_root: &'a Path,
    pub bin_dir: &'a Path,
    pub hooks_dir: &'a Path,
    pub router_skill: Option<&'a Path>,
}

#[derive(Debug)]
pub enum InstallError {
    UnsupportedProvider(String),
    Failed(String),
}

impl fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedProvider(provider) => {
                write!(formatter, "unsupported provider: {provider}")
            }
            Self::Failed(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for InstallError {}

pub fn install_project_hooks(
    _project_path: &Path,
    provider: &str,
    _paths: &InstallPaths<'_>,
) -> Result<Vec<PathBuf>, InstallError> {
    Err(InstallError::UnsupportedProvider(provider.to_owned()))
}

#[cfg(test)]
#[path = "provider_project_hooks/tests.rs"]
mod tests;
