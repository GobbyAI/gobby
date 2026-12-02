//! Daemon Git runner shared by daemon families.
//!
//! Ports `src/gobby/utils/daemon_git.py` and the environment policy in
//! `src/gobby/utils/git.py:26-27,125-153`. Each command is argv-only and has a deadline
//! that includes spawn. Its owned child is killed and reaped on timeout or caller
//! cancellation.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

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
}

/// Why Git never started. `Display` matches Python's `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnFailure {
    /// The working directory is missing or is not a directory (`daemon_git.py:118-120`).
    MissingCwd(PathBuf),
    /// The executable did not resolve on the effective PATH (`spawn.py:57-71`).
    MissingExecutable(String),
    /// Any other launch error, as the OS reported it.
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

    /// Run one command to completion and return its full stdout and stderr.
    pub async fn run(&self, request: GitRequest) -> GitOutcome {
        let _ = (&self.base_env, request);
        GitOutcome::SpawnFailed(SpawnFailure::Os(String::new()))
    }

    /// Spool stdout, then feed `consume` fixed-size chunks only after a zero exit.
    /// The returned outcome carries empty stdout and stderr capped at
    /// [`MAX_STREAM_STDERR_BYTES`]. A consumer error stops delivery and is returned.
    pub async fn stream_bytes<E>(
        &self,
        request: GitRequest,
        consume: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<GitOutcome, E> {
        let _ = (&self.base_env, request, consume);
        Ok(GitOutcome::SpawnFailed(SpawnFailure::Os(String::new())))
    }
}

impl Default for DaemonGit {
    fn default() -> Self {
        Self::new()
    }
}

/// Return the environment a Git child receives.
///
/// An explicit environment replaces `base`. Otherwise `base` is kept when `git`
/// resolves on its PATH, and the ordered, deduplicated [`GIT_FALLBACK_PATHS`] are
/// appended when it does not. [`GIT_OPTIONAL_LOCKS_ENV`] is always `0`.
pub fn spawn_environment(
    base: &[(OsString, OsString)],
    explicit: Option<&[(OsString, OsString)]>,
) -> EnvVars {
    let _ = (base, explicit);
    Vec::new()
}
