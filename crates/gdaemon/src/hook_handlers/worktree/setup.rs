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
    BASE_ENV_ALLOW, CancelSignal, Capture, ChildError, ChildSpec, EnvPolicy, LeaderExit,
    LookupMode, ProviderEnvironment, RunOutcome, RunSpec, resolve_executable, run, run_blocking,
};
use gobby_core::version_pins::MANAGED_BIN_VERSION_PINS;
use regex::Regex;

use super::{WorktreeFailure, blocking};

/// The longest version probe; a pin's own timeout may be shorter.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// The most bytes of `gcode --version` output read for the version. No other child output is
/// kept: messages carry fixed failure classes and numbers only, never what the child printed.
const VERSION_KEEP: usize = 256;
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
        self.install_with_owner(path, false).await
    }

    pub(crate) async fn install_with_owner(&self, path: &Path, owned: bool) -> bool {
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
        let run = move || installer.install(&request);
        let installed = if owned {
            let installed = blocking(run);
            tokio::task::yield_now().await;
            Ok(installed)
        } else {
            tokio::task::spawn_blocking(run).await
        };
        match installed {
            Ok(Ok(installed)) => {
                let outside = installed
                    .written
                    .iter()
                    .filter(|file| !file.starts_with(path))
                    .count();
                if outside > 0 {
                    tracing::warn!(
                        "worktree: the {provider} hook installer reported {outside} file(s) outside the checkout"
                    );
                    return false;
                }
                tracing::info!(
                    "worktree: installed {provider} hooks ({} file(s))",
                    installed.written.len()
                );
                true
            }
            Ok(Err(ProviderHookError::UnsupportedProvider(_))) => {
                tracing::warn!("worktree: no hook installer for provider {provider}");
                false
            }
            Ok(Err(ProviderHookError::Failed(_))) => {
                tracing::warn!("worktree: the {provider} hook installer failed");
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
            return Err(not_found());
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
            Ended::Exited(code, _) => Err(WorktreeFailure(format!("gcode pin exited {code}"))),
            Ended::TimedOut => Err(WorktreeFailure("gcode timed out during the pin".into())),
        }
    }

    /// Refuses a `gcode` older than its managed pin.
    async fn check_version(&self, gcode: &Path, cwd: &Path) -> Result<(), WorktreeFailure> {
        let args = [OsStr::new("--version")];
        let timeout = self.timeout.min(PROBE_TIMEOUT);
        let stdout = match self.run_gcode(gcode, cwd, &args, timeout).await? {
            Ended::Exited(0, stdout) => stdout,
            Ended::Exited(code, _) => {
                return Err(WorktreeFailure(format!(
                    "gcode version probe exited {code}"
                )));
            }
            Ended::TimedOut => {
                return Err(WorktreeFailure(
                    "gcode timed out during the version probe".into(),
                ));
            }
        };
        let text = String::from_utf8_lossy(&stdout);
        let Some(found) = VERSION.captures(&text).map(|caps| caps[1].to_string()) else {
            return Err(WorktreeFailure("unable to parse the gcode version".into()));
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
            stdout: Capture::Head(VERSION_KEEP),
            stderr: Capture::Head(0),
            leader_exit: LeaderExit::AwaitEof,
        };
        let now = Instant::now();
        let deadline = now
            .checked_add(timeout)
            .unwrap_or(now + IndexPin::DEFAULT_TIMEOUT);
        let outcome = if let Some(replay_deadline) =
            crate::front_door::hook_execution::replay::replay_deadline()
        {
            if now >= replay_deadline {
                return Ok(Ended::TimedOut);
            }
            // The pin child can write, so the replay owns its stop and reap as well.
            let outcome = blocking(|| run_blocking(spec, deadline.min(replay_deadline)));
            tokio::task::yield_now().await;
            outcome
        } else {
            run(spec, deadline, CancelSignal::new()).await
        };
        match outcome {
            RunOutcome::Exited { code, capture, .. } => Ok(Ended::Exited(code, capture.stdout)),
            RunOutcome::TimedOut { .. } => Ok(Ended::TimedOut),
            RunOutcome::Signaled { signal, .. } => {
                Err(WorktreeFailure(format!("gcode stopped by signal {signal}")))
            }
            RunOutcome::SpawnFailed(ChildError::ExecutableNotFound) => Err(not_found()),
            RunOutcome::SpawnFailed(error) => {
                Err(WorktreeFailure(format!("gcode could not run: {error}")))
            }
            RunOutcome::Cancelled { .. } | RunOutcome::StageUnmet { .. } => {
                Err(WorktreeFailure("gcode ended without an exit status".into()))
            }
        }
    }
}

/// How a `gcode` run ended when it ran: its exit code and the head of its stdout, or its deadline.
enum Ended {
    Exited(i32, Vec<u8>),
    TimedOut,
}

fn not_found() -> WorktreeFailure {
    WorktreeFailure("gcode binary not found".into())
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
