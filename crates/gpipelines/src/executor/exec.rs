//! The `exec` step handler and its subprocess seam.
//!
//! Mirrors `execute_exec_step` (`src/gobby/workflows/pipeline/handlers.py:152-199`): the
//! rendered command is split with Python `shlex.split` and run as an argv, never through a
//! shell. The executor never logs the command text, which can carry resolved secrets.

use std::fmt;
use std::io;

use gobby_core::json::python_float_repr;
use gobby_runtime::classifier::shlex;
use gobby_runtime::pystr;
use serde_json::{Value, json};

use super::host::BoxFuture;

/// The default `timeout_seconds` (`handlers.py:159`).
const DEFAULT_TIMEOUT_SECONDS: f64 = 300.0;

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

/// One `exec` step's process request. `Debug` never prints the argv, which can carry
/// resolved secrets.
#[derive(Clone, PartialEq)]
pub struct ExecRequest {
    /// The `shlex.split` argv; `argv[0]` is resolved through `PATH`.
    pub argv: Vec<String>,
    /// Seconds before the runner kills the child: the rendered `timeout_seconds`, or 300.
    pub timeout_seconds: f64,
    pub environment: ChildEnvironment,
    pub working_directory: ChildWorkingDirectory,
}

impl fmt::Debug for ExecRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExecRequest")
            .field("argv", &format_args!("<redacted>"))
            .field("timeout_seconds", &self.timeout_seconds)
            .field("environment", &self.environment)
            .field("working_directory", &self.working_directory)
            .finish()
    }
}

/// How one child process ended. `Debug` prints stream lengths, never their bytes.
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

impl fmt::Debug for ExecOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited {
                code,
                stdout,
                stderr,
            } => formatter
                .debug_struct("Exited")
                .field("code", code)
                .field("stdout_bytes", &stdout.len())
                .field("stderr_bytes", &stderr.len())
                .finish(),
            Self::Signaled {
                signal,
                stdout,
                stderr,
            } => formatter
                .debug_struct("Signaled")
                .field("signal", signal)
                .field("stdout_bytes", &stdout.len())
                .field("stderr_bytes", &stderr.len())
                .finish(),
            Self::TimedOut => formatter.write_str("TimedOut"),
            Self::SpawnFailed(error) => formatter
                .debug_struct("SpawnFailed")
                .field("kind", &error.kind())
                .field("errno", &error.raw_os_error())
                .finish(),
        }
    }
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
    let argv = match shlex::split(command) {
        Ok(argv) => argv,
        Err(error) => return result("", &error.to_string(), json!(1)),
    };
    let Some(program) = argv.first().cloned() else {
        return result("", "Empty command", json!(1));
    };
    if argv.iter().any(|arg| arg.contains('\0')) {
        return result("", "embedded null byte", json!(1));
    }
    let request = ExecRequest {
        argv,
        timeout_seconds: timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        environment: ChildEnvironment::Inherit,
        working_directory: ChildWorkingDirectory::Inherit,
    };
    match runner.run(request).await {
        ExecOutcome::Exited {
            code,
            stdout,
            stderr,
        } => result(&lossy(&stdout), &lossy(&stderr), json!(code)),
        ExecOutcome::Signaled {
            signal,
            stdout,
            stderr,
        } => result(&lossy(&stdout), &lossy(&stderr), json!(-i64::from(signal))),
        ExecOutcome::TimedOut => {
            let seconds = timeout_seconds.map_or_else(|| "300".to_owned(), python_float_repr);
            result(
                "",
                &format!("Command timed out after {seconds}s"),
                json!(-1),
            )
        }
        ExecOutcome::SpawnFailed(error) => result("", &os_error_text(&error, &program), json!(1)),
    }
}

fn result(stdout: &str, stderr: &str, exit_code: Value) -> Value {
    json!({"stdout": stdout, "stderr": stderr, "exit_code": exit_code})
}

/// `bytes.decode("utf-8", errors="replace")`.
fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// CPython's `str(OSError(errno, strerror, filename))`: `[Errno N] strerror: 'filename'`.
/// The strerror text is the platform's, as Python's is. An error without an errno gets a
/// fixed text naming only its kind, so the runner's own message never reaches the step.
fn os_error_text(error: &io::Error, program: &str) -> String {
    let Some(errno) = error.raw_os_error() else {
        return format!("spawn failed: {}", error.kind());
    };
    let text = error.to_string();
    let strerror = text
        .strip_suffix(&format!(" (os error {errno})"))
        .unwrap_or(&text);
    format!("[Errno {errno}] {strerror}: {}", pystr::repr(program))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_errors_without_errno_carry_only_their_kind() {
        let error = io::Error::other("synthetic-runner-sentinel-7c1f");
        let text = os_error_text(&error, "synthetic-tool");
        assert_eq!(text, "spawn failed: other error");
        assert!(!text.contains("synthetic-runner-sentinel-7c1f"));
        assert!(!text.contains("synthetic-tool"));
    }

    #[test]
    fn spawn_errors_with_errno_keep_python_text() {
        let error = io::Error::from_raw_os_error(2);
        assert_eq!(
            os_error_text(&error, "synthetic-tool"),
            "[Errno 2] No such file or directory: 'synthetic-tool'"
        );
    }
}
