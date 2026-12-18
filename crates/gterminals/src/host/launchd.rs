//! The gterm host as a per-user launchd job on macOS.
//!
//! A host started as a launchd job is its own responsible process, so pane
//! shells and the builds they run are attributed to it instead of to
//! themselves. The job is bootstrapped from a plist written under
//! `<socket_dir>/launchd/`, and the plist is deleted on every exit path. The
//! host's environment is what the plain spawn passes, minus the supervisor
//! descriptor, which names nothing inside a launchd job.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::HostOptions;

/// Every gterm host job label starts with this prefix. [`job_label`] appends
/// the first 12 hex digits of sha256(resolved socket_dir), so an isolated test
/// daemon or a second GOBBY_HOME never shares, and so never boots out, the
/// production job.
pub const LABEL_PREFIX: &str = "com.gobby.gterm";
pub const LABEL_DIGEST_CHARS: usize = 12;
pub const LAUNCHCTL: &str = "/bin/launchctl";
pub const LAUNCHD_DIR_NAME: &str = "launchd";
/// launchctl answers `list` and `bootstrap` locally; a slower call is a failed
/// call, so the spawn falls back instead of hanging.
pub const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(10);
/// launchctl stderr is surfaced only as a truncated, escaped excerpt.
pub const STDERR_EXCERPT_CHARS: usize = 200;
/// `launchctl list <label>` exits with this status when the label is not loaded.
pub const NOT_FOUND_EXIT: i32 = 113;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchctlOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs one launchctl argv (argv[0] is [`LAUNCHCTL`]) with no shell. A call
/// that outlives [`LAUNCHCTL_TIMEOUT`] returns `ErrorKind::TimedOut`.
pub trait Launchctl: Send + Sync + std::fmt::Debug {
    fn run(&self, argv: &[OsString]) -> std::io::Result<LaunchctlOutput>;
}

#[derive(Debug, Default)]
pub struct SystemLaunchctl;

impl Launchctl for SystemLaunchctl {
    fn run(&self, _argv: &[OsString]) -> std::io::Result<LaunchctlOutput> {
        todo!("pair 1 GREEN")
    }
}

/// The launchctl runner the daemon uses: macOS only.
pub fn platform_launchctl() -> Option<Arc<dyn Launchctl>> {
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    ForbiddenCharacter,
    UnsafeDirectory,
    PlistExists,
}

impl Refusal {
    pub fn kind(self) -> &'static str {
        match self {
            Self::ForbiddenCharacter => "forbidden_character",
            Self::UnsafeDirectory => "unsafe_directory",
            Self::PlistExists => "plist_exists",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LaunchdError {
    /// Refused before anything was written or bootstrapped.
    #[error("{}", .0.kind())]
    Refused(Refusal),
    /// launchd reports a host running under the label: never fall back or boot out.
    #[error("host_running")]
    HostRunning,
    /// A launchctl call before bootstrap failed or timed out.
    #[error("launchctl_failed")]
    LaunchctlFailed,
    /// `launchctl bootstrap` failed; carries the escaped stderr excerpt.
    #[error("bootstrap_failed: {0}")]
    BootstrapFailed(String),
}

impl LaunchdError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Refused(refusal) => refusal.kind(),
            Self::HostRunning => "host_running",
            Self::LaunchctlFailed => "launchctl_failed",
            Self::BootstrapFailed(_) => "bootstrap_failed",
        }
    }

    /// Every error except a running host takes the plain spawn.
    pub fn falls_back(&self) -> bool {
        !matches!(self, Self::HostRunning)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobState {
    pub loaded: bool,
    pub pid: Option<u32>,
    pub last_exit_status: Option<i32>,
}

/// What the plain spawn would run, as one job.
#[derive(Debug, Clone)]
pub struct JobSpec<'a> {
    pub socket_dir: &'a Path,
    pub argv: &'a [OsString],
    pub env: &'a [(OsString, OsString)],
    pub log_path: &'a Path,
    pub cwd: &'a Path,
}

pub fn label_for_resolved(_resolved_socket_dir: &str) -> String {
    todo!("pair 1 GREEN")
}

pub fn job_label(_socket_dir: &Path) -> std::io::Result<String> {
    todo!("pair 1 GREEN")
}

/// The argv the plain spawn runs for `options`.
pub fn host_argv(_options: &HostOptions) -> Vec<OsString> {
    todo!("pair 1 GREEN")
}

/// The plain spawn's environment from `base`, minus the supervisor descriptor.
pub fn host_environment(
    _base: impl IntoIterator<Item = (OsString, OsString)>,
    _options: &HostOptions,
) -> Vec<(OsString, OsString)> {
    todo!("pair 1 GREEN")
}

pub fn plist_xml(_label: &str, _spec: &JobSpec<'_>) -> Result<Vec<u8>, LaunchdError> {
    todo!("pair 1 GREEN")
}

pub fn prepare_dir(_socket_dir: &Path, _uid: u32) -> Result<PathBuf, LaunchdError> {
    todo!("pair 1 GREEN")
}

pub fn write_plist(_dir: &Path, _label: &str, _data: &[u8]) -> Result<PathBuf, LaunchdError> {
    todo!("pair 1 GREEN")
}

pub fn job_state(_launchctl: &dyn Launchctl, _label: &str) -> Result<JobState, LaunchdError> {
    todo!("pair 1 GREEN")
}

/// Bootstrap the host job and return its label.
pub fn launch(
    _launchctl: &dyn Launchctl,
    _uid: u32,
    _spec: &JobSpec<'_>,
) -> Result<String, LaunchdError> {
    todo!("pair 1 GREEN")
}

/// Boot out `label` only when launchd shows no host running under it.
pub fn bootout_exited(
    _launchctl: &dyn Launchctl,
    _uid: u32,
    _label: &str,
) -> Result<bool, LaunchdError> {
    todo!("pair 1 GREEN")
}

#[cfg(test)]
mod tests;
