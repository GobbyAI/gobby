//! The launch spec `start` builds and `relaunch` spawns again: the serve program and its
//! arguments (the loopback wrap included), the child environment, the working directory and the
//! log paths. A relaunch reuses it unchanged, so the second daemon runs on the same home, the
//! same run database and the same ports as the first.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde_json::json;

use super::{FullDaemon, FullDaemonError, io_error};

/// The backend bootstrap the argv runs unless the builder chose another, relative to the
/// repository root.
pub(super) const DEFAULT_BACKEND_SCRIPT: &str = "tests/e2e/readiness_bootstrap.py";

/// Everything needed to spawn gdaemon (or the chosen serve binary) again.
#[derive(Debug)]
pub(super) struct LaunchSpec {
    program: OsString,
    args: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    working_dir: PathBuf,
    stdout_log: PathBuf,
    stderr_log: PathBuf,
}

impl FullDaemon {
    /// The value the harness's own launch gives the variable `name`, for a test whose product code
    /// starts the next daemon. It can be a secret: never print it.
    pub fn launch_variable(&self, name: &str) -> Option<&OsStr> {
        let launch = self.launch.as_ref()?;
        // As in `spawn`, the last entry of a name counts.
        let (_, value) = launch.environment.iter().rfind(|(key, _)| key == name)?;
        Some(value)
    }
}

impl LaunchSpec {
    /// The spec for `command`'s program and arguments, which is either the plain `serve` command
    /// or its loopback wrap. Nothing else is read from `command`: the environment is replaced.
    pub(super) fn new(
        command: &Command,
        environment: Vec<(OsString, OsString)>,
        working_dir: &Path,
        logs: &Path,
    ) -> Self {
        Self {
            program: command.get_program().to_owned(),
            args: command.get_args().map(ToOwned::to_owned).collect(),
            environment,
            working_dir: working_dir.to_path_buf(),
            // Routed logging writes logs/daemon.log itself, so the stdout capture has its own file.
            stdout_log: logs.join("daemon_stdout.log"),
            stderr_log: logs.join("daemon_error.log"),
        }
    }

    /// Spawns the launch with only its own environment. gdaemon leads its own process group, so
    /// teardown and `kill_hard` can signal the whole group (Unix). The logs are appended to, so
    /// a relaunch keeps what the killed daemon wrote.
    pub(super) fn spawn(&self) -> Result<Child, FullDaemonError> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .env_clear()
            .envs(self.environment.iter().map(|(name, value)| (name, value)))
            .current_dir(&self.working_dir)
            .stdin(Stdio::null())
            .stdout(append_log(&self.stdout_log)?)
            .stderr(append_log(&self.stderr_log)?);
        #[cfg(unix)]
        command.process_group(0);
        command
            .spawn()
            .map_err(|error| FullDaemonError::Io(format!("spawn gdaemon: {error}")))
    }
}

/// The backend command gdaemon runs, as the JSON argv `GOBBY_BACKEND_COMMAND` carries: the
/// checkout's interpreter, the bootstrap script, then `gobby.runner --config <config>`.
pub(super) fn backend_command(python: &Path, script: &Path, config: &Path) -> String {
    json!([
        python.display().to_string(),
        script.display().to_string(),
        "gobby.runner",
        "--config",
        config.display().to_string(),
    ])
    .to_string()
}

fn append_log(path: &Path) -> Result<File, FullDaemonError> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(io_error("open a log file"))
}
