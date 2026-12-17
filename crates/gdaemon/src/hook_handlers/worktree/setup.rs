//! Provider-hook setup and the code-index pin for a worktree a hook created.
//!
//! [`ProviderHookSetup::install`] backs [`super::WorktreePorts::install_provider_hooks`]: it calls
//! the injected [`ProviderHookInstaller`], logs every outcome and reports only whether the hooks
//! were installed, so a failure never stops the worktree. [`IndexPin::pin`] backs
//! [`super::WorktreePorts::pin_index`]: it runs the installed `gcode pin` for the new checkout, and
//! an error there makes the caller roll the checkout back.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::child::ProviderEnvironment;

use super::WorktreeFailure;

/// Writes one provider's hook configuration into a project checkout. It runs on the blocking pool.
pub trait ProviderHookInstaller: Send + Sync + 'static {
    fn install(
        &self,
        request: &ProviderHookRequest,
    ) -> Result<ProviderHookInstalled, ProviderHookError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderHookRequest {
    pub project_path: PathBuf,
    pub provider: String,
    pub mode: InstallMode,
}

/// Where the hooks go. A worktree takes project-scoped hooks only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMode {
    Project,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderHookInstalled {
    pub written: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderHookError {
    UnsupportedProvider(String),
    Failed(String),
}

impl fmt::Display for ProviderHookError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedProvider(provider) => {
                write!(formatter, "no hook installer for provider {provider}")
            }
            Self::Failed(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for ProviderHookError {}

/// The provider whose hooks a new worktree gets, and the installer that writes them.
pub struct ProviderHookSetup<I> {
    pub provider: Option<String>,
    pub installer: Arc<I>,
}

impl<I: ProviderHookInstaller> ProviderHookSetup<I> {
    /// Installs the provider's project hooks in `path`. True only when the installer succeeded.
    pub async fn install(&self, _path: &Path) -> bool {
        todo!()
    }
}

/// How the installed `gcode` pins a new checkout into its parent's code index.
pub struct IndexPin {
    /// Whether code indexing runs. Pinning needs the parent index, so it is skipped when off.
    pub indexing_enabled: bool,
    /// The resolved `gcode`, if one is installed ([`resolve_gcode`]).
    pub gcode: Option<PathBuf>,
    /// The environment `gcode` runs with: the daemon's own.
    pub env: ProviderEnvironment,
    pub timeout: Duration,
}

impl IndexPin {
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

    /// Runs `gcode pin --quiet --project <path>` after checking the installed version.
    pub async fn pin(&self, _path: &Path) -> Result<(), WorktreeFailure> {
        todo!()
    }
}

/// The `gcode` to run: the managed binary in `bin_dir` when it is executable, else the first
/// executable `gcode` on `path_env`.
pub fn resolve_gcode(_bin_dir: Option<&Path>, _path_env: Option<&str>) -> Option<PathBuf> {
    todo!()
}

// The witnesses run shell-script stand-ins for gcode and set Unix file modes.
#[cfg(all(test, unix))]
#[path = "setup/tests.rs"]
mod tests;
