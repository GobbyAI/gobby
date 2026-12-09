//! Run Git in an explicit checkout and capture its byte streams.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

mod engine;

#[derive(Debug, PartialEq, Eq)]
pub struct GitOutput {
    pub status: GitExit,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitExit {
    Code(i32),
    Signaled,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GitChildError {
    #[error("Git command timed out")]
    TimedOut,
    #[error("Git command could not run")]
    SpawnFailed,
}

/// Run `git -C root` with the caller's literal arguments and optional input bytes.
///
/// Git environment selectors are removed. Nonzero exit codes are completed results.
pub fn run_git(
    root: &Path,
    args: &[OsString],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOutput, GitChildError> {
    run_with_observer(root, args, stdin, timeout, |_| {})
}

fn run_with_observer(
    root: &Path,
    args: &[OsString],
    stdin: Option<&[u8]>,
    timeout: Duration,
    on_spawn: impl FnOnce(u32),
) -> Result<GitOutput, GitChildError> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    for (name, _) in std::env::vars_os() {
        if is_git_variable(&name, cfg!(windows)) {
            command.env_remove(name);
        }
    }

    engine::run(&mut command, stdin, timeout, on_spawn)
}

fn is_git_variable(name: &OsStr, ignore_ascii_case: bool) -> bool {
    let Some(prefix) = name.as_encoded_bytes().get(..4) else {
        return false;
    };
    if ignore_ascii_case {
        prefix.eq_ignore_ascii_case(b"GIT_")
    } else {
        prefix == b"GIT_"
    }
}

#[cfg(all(test, unix))]
fn run_git_observed(
    root: &Path,
    args: &[OsString],
    timeout: Duration,
    on_spawn: impl FnOnce(u32),
) -> Result<GitOutput, GitChildError> {
    run_with_observer(root, args, None, timeout, on_spawn)
}

#[cfg(test)]
#[path = "git_child/tests.rs"]
mod tests;
