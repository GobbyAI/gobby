//! Finds the installed `gdaemon` and runs its one-shot subcommands.
//!
//! `gclient` holds no datastore connection, so a verb that needs the hub asks a `gdaemon`
//! one-shot. A secret never goes into the arguments, which other processes can read.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::CommandError;

/// An installed `gdaemon` that can be run.
#[derive(Debug)]
pub struct Gdaemon {
    path: PathBuf,
    config_path: Option<PathBuf>,
}

/// What a one-shot wrote to standard output, and its exit code.
#[derive(Debug)]
pub struct GdaemonReply {
    pub exit: i32,
    pub stdout: Vec<u8>,
}

impl Gdaemon {
    /// The managed binary in `bin_dir`, the directory that promotions replace, or else the first
    /// one on `search_path`.
    ///
    /// A relative `PATH` entry is skipped: it would run whatever the working directory holds.
    pub fn find(bin_dir: &Path, search_path: Option<&OsStr>) -> Result<Self, CommandError> {
        let name = format!("gdaemon{}", std::env::consts::EXE_SUFFIX);
        std::iter::once(bin_dir.to_path_buf())
            .chain(
                search_path
                    .map(std::env::split_paths)
                    .into_iter()
                    .flatten()
                    .filter(|directory| directory.is_absolute()),
            )
            .map(|directory| directory.join(&name))
            .find(|candidate| is_executable(candidate))
            .map(|path| Self {
                path,
                config_path: None,
            })
            .ok_or_else(|| {
                CommandError::connection(
                    "Error: gdaemon is not installed: it is neither in Gobby's binary directory \
                     nor on PATH. Run `gobby install`.",
                )
            })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn with_config_path(mut self, config_path: Option<PathBuf>) -> Self {
        self.config_path = config_path;
        self
    }

    /// Runs a one-shot on this process's own streams and returns its exit code.
    ///
    /// `environment` reaches the child only.
    pub async fn run<I>(
        &self,
        arguments: I,
        environment: &[(&str, &str)],
    ) -> Result<i32, CommandError>
    where
        I: IntoIterator,
        I::Item: AsRef<OsStr>,
    {
        let status = self
            .command(arguments, environment)
            .status()
            .await
            .map_err(|error| self.failed(&error))?;
        Ok(exit_code(status))
    }

    /// Runs a one-shot without input and captures its standard output. Its standard error stays
    /// this process's own.
    pub async fn read<I>(
        &self,
        arguments: I,
        environment: &[(&str, &str)],
    ) -> Result<GdaemonReply, CommandError>
    where
        I: IntoIterator,
        I::Item: AsRef<OsStr>,
    {
        self.read_command(self.command(arguments, environment))
            .await
    }

    pub(super) async fn read_secret(
        &self,
        arguments: &[&str],
    ) -> Result<GdaemonReply, CommandError> {
        self.read_command(self.secret_command(arguments)).await
    }

    async fn read_command(&self, mut command: Command) -> Result<GdaemonReply, CommandError> {
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .await
            .map_err(|error| self.failed(&error))?;
        Ok(GdaemonReply {
            exit: exit_code(output.status),
            stdout: output.stdout,
        })
    }

    /// Remove passphrase variables and optionally replace inherited stdin with a private frame.
    pub(super) async fn run_secret(
        &self,
        arguments: &[&str],
        input: Option<&[u8]>,
    ) -> Result<i32, CommandError> {
        let mut command = self.secret_command(arguments);
        if input.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command.spawn().map_err(|error| self.failed(&error))?;
        let written = match (input, child.stdin.take()) {
            (Some(input), Some(mut stdin)) => stdin.write_all(input).await,
            _ => Ok(()),
        };
        let status = child.wait().await.map_err(|error| self.failed(&error))?;
        if status.success() {
            written.map_err(|error| self.failed(&error))?;
        }
        Ok(exit_code(status))
    }

    fn secret_command(&self, arguments: &[&str]) -> Command {
        let mut command = self.command(arguments, &[]);
        command
            .env_remove("GOBBY_SECRET_KEK_PASSPHRASE")
            .env_remove("GOBBY_NEW_SECRET_KEK_PASSPHRASE");
        command
    }

    pub(super) fn command<I>(&self, arguments: I, environment: &[(&str, &str)]) -> Command
    where
        I: IntoIterator,
        I::Item: AsRef<OsStr>,
    {
        let mut command = Command::new(&self.path);
        command.args(arguments).envs(environment.iter().copied());
        set_config_path(command.as_std_mut(), self.config_path.as_deref());
        command
    }

    fn failed(&self, error: &std::io::Error) -> CommandError {
        CommandError::connection(format!(
            "Error: could not run {}: {error}",
            self.path.display()
        ))
    }
}

pub(crate) fn set_config_path(command: &mut std::process::Command, path: Option<&Path>) {
    let name = gobby_core::bootstrap::BOOTSTRAP_PATH_ENV;
    match path {
        Some(path) => command.env(name, path),
        None => command.env_remove(name),
    };
}

/// The child's exit code. One that a signal ended reports 128 plus the signal, as a shell does.
fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(1)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}
