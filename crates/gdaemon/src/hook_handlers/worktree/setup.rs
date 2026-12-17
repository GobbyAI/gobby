//! Provider-hook setup and the code-index pin for a worktree a hook created.
//!
//! [`ProviderHookSetup::install`] backs [`super::WorktreePorts::install_provider_hooks`]: it calls
//! the injected [`ProviderHookInstaller`], logs every outcome and reports only whether the hooks
//! were installed, so a failure never stops the worktree. [`IndexPin::pin`] backs
//! [`super::WorktreePorts::pin_index`]: it runs the installed `gcode pin` for the new checkout, and
//! an error there makes the caller roll the checkout back.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use gobby_core::child::{
    BASE_ENV_ALLOW, CancelSignal, Capture, Captured, ChildError, ChildSpec, EnvPolicy, LeaderExit,
    LookupMode, ProviderEnvironment, RunOutcome, RunSpec, resolve_executable, run,
};
use gobby_core::version_pins::MANAGED_BIN_VERSION_PINS;
use regex::Regex;

use super::WorktreeFailure;

/// The longest version probe; a pin's own timeout may be shorter.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// The most bytes of a child's stream kept for a message.
const STREAM_KEEP: usize = 4096;
/// The most characters of child output a message or log line carries.
const MESSAGE_CHARS: usize = 400;
/// Besides [`BASE_ENV_ALLOW`], the only variable `gcode` takes from the daemon: where its state
/// lives. Daemon tokens and every other variable stay out.
const GCODE_ENV_EXTRA: &[&str] = &["GOBBY_HOME"];

static VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(\d+\.\d+\.\d+(?:\.\d+)?)\b").expect("the version pattern compiles")
});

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
    pub async fn install(&self, path: &Path) -> bool {
        let Some(provider) = self.provider.clone() else {
            tracing::debug!("worktree: no provider, so no provider hooks to install");
            return false;
        };
        let request = ProviderHookRequest {
            project_path: path.to_path_buf(),
            provider: provider.clone(),
            mode: InstallMode::Project,
        };
        let installer = Arc::clone(&self.installer);
        match tokio::task::spawn_blocking(move || installer.install(&request)).await {
            Ok(Ok(installed)) => {
                if let Some(outside) = installed
                    .written
                    .iter()
                    .find(|file| !file.starts_with(path))
                {
                    tracing::warn!(
                        "worktree: the {provider} hook installer wrote outside the checkout: {}",
                        outside.display()
                    );
                    return false;
                }
                tracing::info!(
                    "worktree: installed {provider} hooks ({} file(s))",
                    installed.written.len()
                );
                true
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    "worktree: {provider} hooks not installed: {}",
                    safe_text(error.to_string().as_bytes())
                );
                false
            }
            Err(_) => {
                tracing::warn!("worktree: the {provider} hook installer did not finish");
                false
            }
        }
    }
}

/// How the installed `gcode` pins a new checkout into its parent's code index.
pub struct IndexPin {
    /// Whether code indexing runs. Pinning needs the parent index, so it is skipped when off.
    pub indexing_enabled: bool,
    /// The resolved `gcode`, if one is installed ([`resolve_gcode`]).
    pub gcode: Option<PathBuf>,
    /// The daemon's environment. `gcode` takes only [`BASE_ENV_ALLOW`] and `GOBBY_HOME` from it.
    pub env: ProviderEnvironment,
    pub timeout: Duration,
}

impl IndexPin {
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

    /// Runs `gcode pin --quiet --project <path>` after checking the installed version.
    pub async fn pin(&self, path: &Path) -> Result<(), WorktreeFailure> {
        if !self.indexing_enabled {
            return Ok(());
        }
        let Some(gcode) = &self.gcode else {
            return Err(WorktreeFailure("gcode is not installed".into()));
        };
        if resolve_executable(gcode.as_os_str(), path, None, LookupMode::AbsolutePathOnly).is_none()
        {
            return Err(not_found(gcode));
        }
        self.check_version(gcode, path).await?;

        let args = [
            OsStr::new("pin"),
            OsStr::new("--quiet"),
            OsStr::new("--project"),
            path.as_os_str(),
        ];
        match self.run_gcode(gcode, path, &args, self.timeout).await? {
            Ended::Exited(0, _) => Ok(()),
            Ended::Exited(code, capture) => {
                let detail = safe_text(&capture.stderr);
                let detail = if detail.is_empty() {
                    "<no stderr>".to_string()
                } else {
                    detail
                };
                Err(WorktreeFailure(format!("gcode exited {code}: {detail}")))
            }
            Ended::TimedOut(stderr) => Err(timed_out(&args, &stderr)),
        }
    }

    /// Refuses a `gcode` older than its managed pin.
    async fn check_version(&self, gcode: &Path, cwd: &Path) -> Result<(), WorktreeFailure> {
        let args = [OsStr::new("--version")];
        let timeout = self.timeout.min(PROBE_TIMEOUT);
        let capture = match self.run_gcode(gcode, cwd, &args, timeout).await? {
            Ended::Exited(0, capture) => capture,
            Ended::Exited(code, capture) => {
                let detail = safe_text(&capture.stderr);
                return Err(WorktreeFailure(if detail.is_empty() {
                    format!("gcode exited {code}")
                } else {
                    detail
                }));
            }
            Ended::TimedOut(stderr) => return Err(timed_out(&args, &stderr)),
        };
        let text = safe_text(&capture.stdout);
        let Some(found) = VERSION.captures(&text).map(|caps| caps[1].to_string()) else {
            return Err(WorktreeFailure(format!(
                "unable to parse gcode version from: {text}"
            )));
        };
        let floor = MANAGED_BIN_VERSION_PINS
            .iter()
            .find(|pin| pin.name == "gcode")
            .map_or("0.0.0", |pin| pin.version);
        if version_parts(&found) < version_parts(floor) {
            return Err(WorktreeFailure(format!(
                "gcode >= {floor} required; found {found}"
            )));
        }
        Ok(())
    }

    /// Runs `gcode` with an allow-listed environment, bounded output and a deadline.
    async fn run_gcode(
        &self,
        gcode: &Path,
        cwd: &Path,
        args: &[&OsStr],
        timeout: Duration,
    ) -> Result<Ended, WorktreeFailure> {
        let mut allow: Vec<&str> = BASE_ENV_ALLOW.to_vec();
        allow.extend_from_slice(GCODE_ENV_EXTRA);
        let spec = RunSpec {
            child: ChildSpec::new(gcode, cwd).args(args.iter().copied()).env(
                self.env.clone(),
                EnvPolicy::Clear {
                    allow: &allow,
                    overlay: ProviderEnvironment::new(),
                },
            ),
            stdin: None,
            stdout: Capture::Head(STREAM_KEEP),
            stderr: Capture::Tail(STREAM_KEEP),
            leader_exit: LeaderExit::AwaitEof,
        };
        let now = Instant::now();
        let deadline = now
            .checked_add(timeout)
            .unwrap_or(now + IndexPin::DEFAULT_TIMEOUT);
        match run(spec, deadline, CancelSignal::new()).await {
            RunOutcome::Exited { code, capture, .. } => Ok(Ended::Exited(code, capture)),
            RunOutcome::TimedOut { capture, .. } => Ok(Ended::TimedOut(capture.stderr)),
            RunOutcome::Signaled { signal, .. } => {
                Err(WorktreeFailure(format!("gcode stopped by signal {signal}")))
            }
            RunOutcome::SpawnFailed(ChildError::ExecutableNotFound) => Err(not_found(gcode)),
            RunOutcome::SpawnFailed(error) => {
                Err(WorktreeFailure(format!("gcode could not run: {error}")))
            }
            RunOutcome::Cancelled { .. } | RunOutcome::StageUnmet { .. } => {
                Err(WorktreeFailure("gcode ended without an exit status".into()))
            }
        }
    }
}

/// How a `gcode` run ended when it ran.
enum Ended {
    Exited(i32, Captured),
    TimedOut(Vec<u8>),
}

fn not_found(gcode: &Path) -> WorktreeFailure {
    WorktreeFailure(format!("gcode binary not found: {}", gcode.display()))
}

fn timed_out(args: &[&OsStr], stderr: &[u8]) -> WorktreeFailure {
    let command = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let tail = safe_text(stderr);
    WorktreeFailure(if tail.is_empty() {
        format!("gcode timed out: gcode {command}")
    } else {
        format!("gcode timed out: gcode {command}; stderr tail: {tail}")
    })
}

/// Child output fit for a message or a log: lossy UTF-8, each run of whitespace and control
/// characters folded to one space, and only the last [`MESSAGE_CHARS`] characters.
fn safe_text(bytes: &[u8]) -> String {
    let folded = String::from_utf8_lossy(bytes)
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let skip = folded.chars().count().saturating_sub(MESSAGE_CHARS);
    folded.chars().skip(skip).collect()
}

fn version_parts(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

/// The `gcode` to run: the managed binary in `bin_dir` when it is executable, else the first
/// executable `gcode` in an absolute directory of `path_env`.
pub fn resolve_gcode(bin_dir: Option<&Path>, path_env: Option<&str>) -> Option<PathBuf> {
    let unused_cwd = Path::new("/");
    bin_dir
        .map(|dir| dir.join(format!("gcode{}", std::env::consts::EXE_SUFFIX)))
        .and_then(|managed| {
            resolve_executable(
                managed.as_os_str(),
                unused_cwd,
                None,
                LookupMode::AbsolutePathOnly,
            )
        })
        .or_else(|| {
            resolve_executable(
                OsStr::new("gcode"),
                unused_cwd,
                path_env.map(OsStr::new),
                LookupMode::AbsolutePathOnly,
            )
        })
        .map(PathBuf::from)
}

// The witnesses run shell-script stand-ins for gcode and set Unix file modes.
#[cfg(all(test, unix))]
#[path = "setup/tests.rs"]
mod tests;
