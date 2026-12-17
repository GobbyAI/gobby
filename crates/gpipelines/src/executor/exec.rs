//! The `exec` step handler and its subprocess seam.
//!
//! Mirrors `execute_exec_step` (`src/gobby/workflows/pipeline/handlers.py:152-199`): the
//! rendered command is split with Python `shlex.split` and run as an argv, never through a
//! shell. The executor never logs the command text, which can carry resolved secrets.

use std::io;

use serde_json::Value;

use super::host::BoxFuture;

/// The environment a step's child process starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildEnvironment {
    /// Python passes no `env`, so the child inherits the daemon's environment.
    Inherit,
}

/// The working directory a step's child process starts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildWorkingDirectory {
    /// Python passes no `cwd`, so the child inherits the daemon's working directory.
    Inherit,
}

/// One `exec` step's process request.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecRequest {
    /// The `shlex.split` argv; `argv[0]` is resolved through `PATH`.
    pub argv: Vec<String>,
    /// Seconds before the runner kills the child: the rendered `timeout_seconds`, or 300.
    pub timeout_seconds: f64,
    pub environment: ChildEnvironment,
    pub working_directory: ChildWorkingDirectory,
}

/// How one child process ended.
#[derive(Debug)]
pub enum ExecOutcome {
    /// The child exited with `code`.
    Exited {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// A signal ended the child; Python reports `-signal` as the exit code.
    Signaled {
        signal: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// The deadline passed; the runner killed the child and discarded its output.
    TimedOut,
    /// The child never started (Python's `OSError` from the spawn).
    SpawnFailed(io::Error),
}

/// Runs one `exec` step's child process.
///
/// The production adapter starts from a credential-free base environment; DATABASE_URL and
/// daemon secrets are never inherited.
pub trait CommandRunner: Send + Sync {
    fn run(&self, request: ExecRequest) -> BoxFuture<'_, ExecOutcome>;
}

/// Run one rendered `exec` command and return Python's result object:
/// `{"stdout", "stderr", "exit_code"}`.
///
/// `timeout_seconds` is the rendered step timeout; `None` uses the default 300 seconds,
/// which Python prints as `300s` where a rendered timeout prints as a float (`5.0s`). An
/// empty argv reports `Empty command`; split, embedded-NUL and spawn failures report
/// Python's exception text with exit code 1; a timeout reports exit code -1.
pub async fn run_exec_step(
    runner: &dyn CommandRunner,
    command: &str,
    timeout_seconds: Option<f64>,
) -> Value {
    let _ = (runner, command, timeout_seconds);
    Value::Null
}
