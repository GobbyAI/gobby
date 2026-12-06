//! Run Git in an explicit checkout and capture its byte streams.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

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

pub fn run_git(
    _root: &Path,
    _args: &[OsString],
    _stdin: Option<&[u8]>,
    _timeout: Duration,
) -> Result<GitOutput, GitChildError> {
    Err(GitChildError::SpawnFailed)
}

#[cfg(test)]
fn is_git_variable(_name: &std::ffi::OsStr, _ignore_ascii_case: bool) -> bool {
    false
}

#[cfg(all(test, unix))]
fn run_git_observed(
    root: &Path,
    args: &[OsString],
    timeout: Duration,
    _on_spawn: impl FnOnce(u32),
) -> Result<GitOutput, GitChildError> {
    run_git(root, args, None, timeout)
}

#[cfg(test)]
#[path = "git_child/tests.rs"]
mod tests;
