//! Run Git in an explicit checkout and capture its byte streams.

use crate::child::{Capture, ChildSpec, EnvPolicy, LeaderExit, RunOutcome, RunSpec, run_blocking};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::{Duration, Instant};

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
    let cwd = std::env::current_dir().map_err(|_| GitChildError::SpawnFailed)?;
    let environment = std::env::vars_os()
        .filter(|(name, _)| !is_git_variable(name, cfg!(windows)))
        .collect();
    let child = ChildSpec::new("git", cwd)
        .args(
            [OsString::from("-C"), root.as_os_str().to_owned()]
                .into_iter()
                .chain(args.iter().cloned()),
        )
        .env(
            environment,
            EnvPolicy::Inherit {
                remove: &[],
                overlay: Default::default(),
            },
        );
    let spec = RunSpec {
        child,
        stdin: stdin.map(<[u8]>::to_vec),
        stdout: Capture::Uncapped,
        stderr: Capture::Uncapped,
        leader_exit: LeaderExit::AwaitEof,
    };
    let started = Instant::now();
    let mut budget = timeout;
    let deadline = loop {
        if let Some(deadline) = started.checked_add(budget) {
            break deadline;
        }
        budget /= 2;
    };
    let (status, capture) = match run_blocking(spec, deadline) {
        RunOutcome::Exited { code, capture, .. } => (GitExit::Code(code), capture),
        RunOutcome::Signaled { capture, .. } => (GitExit::Signaled, capture),
        RunOutcome::TimedOut { .. } => return Err(GitChildError::TimedOut),
        _ => return Err(GitChildError::SpawnFailed),
    };
    if capture.io.is_some() {
        return Err(GitChildError::SpawnFailed);
    }

    Ok(GitOutput {
        status,
        stdout: capture.stdout,
        stderr: capture.stderr,
    })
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

#[cfg(test)]
#[path = "git_child/tests.rs"]
mod tests;
