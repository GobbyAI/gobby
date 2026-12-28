//! Daemon Git runner shared by daemon families.
//!
//! Ports `src/gobby/utils/daemon_git.py` and the environment policy in
//! `src/gobby/utils/git.py:26-27,125-153`. Each command is argv-only and has a deadline
//! that includes spawn. The worker kills and reaps its child at the deadline.
//! Caller cancellation also kills the child by default.

mod control;
mod spawn;
mod stream;
#[cfg(all(test, unix))]
mod tests;

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::oneshot;

use control::Control;
use spawn::SpawnPlan;
use stream::Report;

pub use spawn::spawn_environment;

/// Byte size of each chunk `DaemonGit::stream_bytes` hands its consumer (`daemon_git.py:83`).
pub const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// Stderr bytes kept by `DaemonGit::stream_bytes` (`daemon_git.py:84`).
pub const MAX_STREAM_STDERR_BYTES: usize = 64 * 1024;
/// Directories appended when `git` does not resolve on the inherited PATH (`git.py:26`).
pub const GIT_FALLBACK_PATHS: [&str; 4] =
    ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];
/// Set to `0` for every daemon Git child (`git.py:27`, `runner.py:99`).
pub const GIT_OPTIONAL_LOCKS_ENV: &str = "GIT_OPTIONAL_LOCKS";

type EnvVars = Vec<(OsString, OsString)>;

/// One argv-only Git command. `args` follow the `git` executable name.
#[derive(Debug, Clone)]
pub struct GitRequest {
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub timeout: Duration,
    /// A trusted explicit environment. It replaces the inherited one.
    pub env: Option<EnvVars>,
    /// Bytes written to stdin. `run` reads them and `stream_bytes` ignores them.
    pub stdin: Option<Vec<u8>>,
    cancel_on_drop: bool,
}

impl GitRequest {
    pub fn new<I, S>(cwd: impl Into<PathBuf>, args: I, timeout: Duration) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            args: args.into_iter().map(Into::into).collect(),
            cwd: cwd.into(),
            timeout,
            env: None,
            stdin: None,
            cancel_on_drop: true,
        }
    }

    #[must_use]
    pub fn with_env<I, K, V>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        self.env = Some(
            vars.into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        );
        self
    }

    #[must_use]
    pub fn with_stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(bytes.into());
        self
    }

    /// Let a `DaemonGit::run` worker finish after its caller drops the future.
    /// The worker still enforces the original deadline and reaps the process group.
    #[must_use]
    pub fn finish_after_drop(mut self) -> Self {
        self.cancel_on_drop = false;
        self
    }
}

/// Why Git never started. `Display` matches Python's `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnFailure {
    /// The working directory is missing or is not a directory (`daemon_git.py:118-120`).
    MissingCwd(PathBuf),
    /// The executable did not resolve on the effective PATH (`spawn.py:57-71`).
    MissingExecutable(String),
    /// Any other launch or worker I/O error, as the OS reported it.
    Os(String),
}

impl fmt::Display for SpawnFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCwd(path) => write!(
                f,
                "[Errno 2] No such file or directory: '{}'",
                path.display()
            ),
            Self::MissingExecutable(name) => {
                write!(f, "[Errno 2] No such file or directory: '{name}'")
            }
            Self::Os(message) => f.write_str(message),
        }
    }
}

/// Result of one Git command (`GitOk`, `GitFailed` and `GitTimeout` in `daemon_git.py:29-60`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitOutcome {
    /// Git ran and exited. `code` is 0 on success and negative for a signal, as in Python.
    Exited {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    SpawnFailed(SpawnFailure),
    /// The deadline passed. `stderr` carries the timeout diagnostic, or is empty for a
    /// non-positive timeout that never spawned.
    TimedOut {
        timeout: Duration,
        stderr: String,
    },
}

/// Runs Git against an environment snapshot taken when it is built.
#[derive(Debug, Clone)]
pub struct DaemonGit {
    base_env: EnvVars,
}

impl DaemonGit {
    /// Snapshot the daemon's process environment.
    pub fn new() -> Self {
        Self::with_environment(std::env::vars_os())
    }

    /// Use `vars` as the inherited environment instead of the process environment.
    pub fn with_environment<I, K, V>(vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        Self {
            base_env: vars
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        }
    }

    /// Derive a runner for a caller-owned temporary Git index.
    /// A request with an explicit environment still uses that environment.
    pub fn with_index_file(&self, path: &Path) -> Self {
        let mut git = self.clone();
        git.base_env.retain(|(name, _)| name != "GIT_INDEX_FILE");
        git.base_env
            .push(("GIT_INDEX_FILE".into(), path.as_os_str().to_owned()));
        git
    }

    /// Derive a runner that sets the named `vars` on top of this one's environment.
    /// A request with an explicit environment still uses that environment.
    pub fn with_variables<const N: usize>(&self, vars: [(&str, &str); N]) -> Self {
        let mut git = self.clone();
        for (name, value) in vars {
            git.base_env.retain(|(known, _)| known != name);
            git.base_env.push((name.into(), value.into()));
        }
        git
    }

    /// Run one command to completion and return its full stdout and stderr.
    pub async fn run(&self, request: GitRequest) -> GitOutcome {
        let GitRequest {
            args,
            cwd,
            timeout,
            env,
            stdin,
            cancel_on_drop,
        } = request;
        let (plan, control) = match self.prepare(args, &cwd, timeout, env.as_deref()) {
            Ok(prepared) => prepared,
            Err(outcome) => return outcome,
        };
        let worker = Arc::clone(&control);
        let report = launch(move || stream::run_worker(&plan, stdin, &worker));
        match control::finish(&control, timeout, report, cancel_on_drop).await {
            Ok(Report::Exited {
                code,
                output,
                stderr,
            }) => GitOutcome::Exited {
                code,
                stdout: output,
                stderr,
            },
            Ok(Report::SpawnFailed(failure)) => GitOutcome::SpawnFailed(failure),
            Err(outcome) => outcome,
        }
    }

    /// Spool stdout, then feed `consume` fixed-size chunks only after a zero exit.
    /// The returned outcome carries empty stdout and stderr capped at
    /// [`MAX_STREAM_STDERR_BYTES`]. A consumer error stops delivery and is returned.
    pub async fn stream_bytes<E>(
        &self,
        request: GitRequest,
        consume: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<GitOutcome, E> {
        let GitRequest {
            args,
            cwd,
            timeout,
            env,
            ..
        } = request;
        let (plan, control) = match self.prepare(args, &cwd, timeout, env.as_deref()) {
            Ok(prepared) => prepared,
            Err(outcome) => return Ok(outcome),
        };
        let worker = Arc::clone(&control);
        let report = launch(move || stream::stream_worker(&plan, &worker));
        let (code, mut stdout, stderr) =
            match control::finish(&control, timeout, report, true).await {
                Ok(Report::Exited {
                    code,
                    output,
                    stderr,
                }) => (code, output, stderr),
                Ok(Report::SpawnFailed(failure)) => return Ok(GitOutcome::SpawnFailed(failure)),
                Err(outcome) => return Ok(outcome),
            };
        if code == 0 {
            match stream::consume_spool(&control, &mut stdout, consume) {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    let diagnostic = control.expired_diagnostic().unwrap_or_default();
                    let stderr = format!("Git timed out: {diagnostic} cleanup_seconds=0.000");
                    return Ok(GitOutcome::TimedOut { timeout, stderr });
                }
                Ok(Err(error)) => return Err(error),
                Err(error) => {
                    return Ok(GitOutcome::SpawnFailed(SpawnFailure::Os(error.to_string())));
                }
            }
        }
        Ok(GitOutcome::Exited {
            code,
            stdout: Vec::new(),
            stderr,
        })
    }

    /// Apply the non-positive timeout and `os.path.abspath` steps that precede spawn
    /// (`daemon_git.py:322-329`).
    fn prepare(
        &self,
        args: Vec<OsString>,
        cwd: &Path,
        timeout: Duration,
        explicit: Option<&[(OsString, OsString)]>,
    ) -> Result<(SpawnPlan, Arc<Control>), GitOutcome> {
        if timeout.is_zero() {
            return Err(GitOutcome::TimedOut {
                timeout,
                stderr: String::new(),
            });
        }
        let cwd = spawn::absolute(cwd)
            .map_err(|error| GitOutcome::SpawnFailed(SpawnFailure::Os(error.to_string())))?;
        let env = spawn_environment(&self.base_env, explicit);
        let plan = SpawnPlan {
            cwd,
            args,
            env,
            #[cfg(test)]
            spawn_delay: Duration::ZERO,
        };
        Ok((plan, Control::new(timeout)))
    }
}

impl Default for DaemonGit {
    fn default() -> Self {
        Self::new()
    }
}

/// Run a worker on its own thread and return the channel it reports on. A failed
/// thread start drops the sender, which `control::finish` reports as a launch error.
fn launch<T: Send + 'static>(worker: impl FnOnce() -> T + Send + 'static) -> oneshot::Receiver<T> {
    let (sender, receiver) = oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("gobby-daemon-git".into())
        .spawn(move || {
            let _ = sender.send(worker());
        });
    receiver
}
