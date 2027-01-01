//! Run Git in an explicit checkout and capture its byte streams.

use crate::child::{
    Capture, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
    run_blocking,
};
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
/// Git environment selectors are removed. Nonzero exit codes are completed results. The file
/// monitor and signature display are off, and Git takes only the locks a write needs. The owner's
/// hooks still run, so a caller that compares working files outside [`crate::git_checkout`] sets
/// `core.hooksPath` itself.
pub fn run_git(
    root: &Path,
    args: &[OsString],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOutput, GitChildError> {
    run_git_with_overlay(root, args, stdin, timeout, ProviderEnvironment::new())
}

/// [`run_git`] for a read of the objects already here: a missing one fails the command, and Git
/// does not fetch it.
pub fn run_git_without_fetching(
    root: &Path,
    args: &[OsString],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOutput, GitChildError> {
    let overlay = [("GIT_NO_LAZY_FETCH", "1"), ("GIT_TERMINAL_PROMPT", "0")]
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .into_iter()
        .collect();
    run_git_with_overlay(root, args, stdin, timeout, overlay)
}

/// Run a local removal command after the repository configuration has been admitted.
pub fn run_git_for_local_removal(
    root: &Path,
    args: &[OsString],
    timeout: Duration,
) -> Result<GitOutput, GitChildError> {
    run_git_for_local_removal_with_input(root, args, None, timeout)
}

/// Use the same removal environment for a Git reference transaction on stdin.
pub fn run_git_for_local_removal_with_input(
    root: &Path,
    args: &[OsString],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOutput, GitChildError> {
    let overlay = [
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", NULL_DEVICE),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("GIT_NO_REPLACE_OBJECTS", "1"),
        ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ]
    .map(|(name, value)| (OsString::from(name), OsString::from(value)))
    .into_iter()
    .collect();
    let args = [
        OsString::from("-c"),
        OsString::from(format!("core.hooksPath={NULL_DEVICE}")),
        OsString::from("-c"),
        OsString::from(format!("core.attributesFile={NULL_DEVICE}")),
    ]
    .into_iter()
    .chain(args.iter().cloned())
    .collect::<Vec<_>>();
    run_git_with_overlay(root, &args, stdin, timeout, overlay)
}

/// Run Git with a child-local C locale for callers parsing human-readable output.
pub fn run_git_in_c_locale(
    root: &Path,
    args: &[OsString],
    timeout: Duration,
) -> Result<GitOutput, GitChildError> {
    let overlay = [(OsString::from("LC_ALL"), OsString::from("C"))]
        .into_iter()
        .collect();
    run_git_with_overlay(root, args, None, timeout, overlay)
}

/// Run Git that may reach a remote, allowing only the listed transports.
///
/// `GIT_ALLOW_PROTOCOL` is set on the child itself, after the inherited Git variables are
/// removed, so it overrides any `protocol.*.allow` the repository configures.
pub fn run_git_with_protocols(
    root: &Path,
    args: &[OsString],
    timeout: Duration,
    protocols: &str,
) -> Result<GitOutput, GitChildError> {
    let overlay = [(
        OsString::from("GIT_ALLOW_PROTOCOL"),
        OsString::from(protocols),
    )]
    .into_iter()
    .collect();
    run_git_with_overlay(root, args, None, timeout, overlay)
}

fn run_git_with_overlay(
    root: &Path,
    args: &[OsString],
    stdin: Option<&[u8]>,
    timeout: Duration,
    mut overlay: ProviderEnvironment,
) -> Result<GitOutput, GitChildError> {
    overlay.extend(
        [
            ("GIT_OPTIONAL_LOCKS", "0"),
            ("GIT_CONFIG_COUNT", "2"),
            ("GIT_CONFIG_KEY_0", "core.fsmonitor"),
            ("GIT_CONFIG_VALUE_0", "false"),
            ("GIT_CONFIG_KEY_1", "log.showSignature"),
            ("GIT_CONFIG_VALUE_1", "false"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value))),
    );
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
                overlay,
            },
        );
    run(child, stdin, timeout)
}

fn run(
    child: ChildSpec<'_>,
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOutput, GitChildError> {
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

/// A public GitHub repository and optional branch or tag, validated for the fixed HTTPS origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRepository {
    owner: String,
    repository: String,
    reference: Option<String>,
}

impl GitHubRepository {
    /// Accepts GitHub-safe owner and repository names and a reference that cannot be read as an
    /// option or a revision range. Returns `None` for anything else.
    pub fn new(owner: &str, repository: &str, reference: Option<&str>) -> Option<Self> {
        let name = |value: &str| {
            !value.is_empty()
                && value.len() <= 100
                && !matches!(value, "." | "..")
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        };
        let reference_ok = |value: &str| {
            !value.is_empty()
                && value.len() <= 200
                && !value.starts_with('-')
                && !value.contains("..")
                && value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'/' | b'-')
                })
        };
        (name(owner) && name(repository) && reference.is_none_or(reference_ok)).then(|| Self {
            owner: owner.to_owned(),
            repository: repository.to_owned(),
            reference: reference.map(str::to_owned),
        })
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }

    pub fn reference(&self) -> Option<&str> {
        self.reference.as_deref()
    }

    fn origin(&self) -> String {
        format!("https://github.com/{}/{}.git", self.owner, self.repository)
    }
}

#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

#[cfg(windows)]
const CLONE_ENV_ALLOW: &[&str] = &["PATH", "PATHEXT", "SYSTEMROOT", "TEMP"];
#[cfg(not(windows))]
const CLONE_ENV_ALLOW: &[&str] = &["PATH"];

/// Settings pinned on the command line. System, global and ambient repository configuration
/// are never read, so these and Git's compiled defaults are the clone's whole configuration.
const CLONE_CONFIG: &[&str] = &[
    "credential.helper=",
    "core.askPass=",
    "core.fsmonitor=false",
    "http.proxy=",
    "http.followRedirects=false",
    "http.sslVerify=true",
    "protocol.allow=never",
    "protocol.https.allow=always",
    "gc.auto=0",
    "maintenance.auto=false",
];

/// Arguments and environment overlay for a shallow GitHub clone into `destination`, whose
/// parent `stage` is the child's working directory and home. Repository discovery stops
/// below the stage's parent.
fn github_clone_command(
    repository: &GitHubRepository,
    stage: &Path,
    destination: &Path,
) -> (Vec<OsString>, ProviderEnvironment) {
    let mut args: Vec<OsString> = Vec::new();
    for setting in CLONE_CONFIG {
        args.extend(["-c", setting].map(OsString::from));
    }
    args.extend(
        [
            "clone",
            "--quiet",
            "--no-tags",
            "--single-branch",
            "--depth=1",
            "--no-recurse-submodules",
            "--template=",
        ]
        .map(OsString::from),
    );
    if let Some(reference) = repository.reference() {
        args.push(format!("--branch={reference}").into());
    }
    args.push("--".into());
    args.push(repository.origin().into());
    args.push(destination.as_os_str().to_owned());

    let ceiling = stage.parent().unwrap_or(stage);
    let overlay = [
        ("HOME", stage.as_os_str()),
        ("GIT_CONFIG_NOSYSTEM", OsStr::new("1")),
        ("GIT_CONFIG_SYSTEM", OsStr::new(NULL_DEVICE)),
        ("GIT_CONFIG_GLOBAL", OsStr::new(NULL_DEVICE)),
        ("GIT_CEILING_DIRECTORIES", ceiling.as_os_str()),
        ("GIT_TERMINAL_PROMPT", OsStr::new("0")),
        ("GIT_ASKPASS", OsStr::new("")),
        ("GCM_INTERACTIVE", OsStr::new("never")),
    ]
    .into_iter()
    .map(|(name, value)| (OsString::from(name), value.to_owned()))
    .collect();
    (args, overlay)
}

/// Shallow-clone a public GitHub repository into `destination`, a direct child of the
/// caller's fresh private `stage` directory.
///
/// The child's environment holds only `PATH` (plus the Windows process essentials) and the
/// fixed overlay above, so no ambient configuration, URL rewrite, credential helper, prompt,
/// proxy, transport or TLS override reaches it. Returned stderr is Git's own text and is not
/// for display. The deadline ends the wait; nothing here promises that a child left behind
/// is torn down.
pub fn clone_github(
    repository: &GitHubRepository,
    stage: &Path,
    destination: &Path,
    timeout: Duration,
) -> Result<GitOutput, GitChildError> {
    if !stage.is_absolute() || destination.parent() != Some(stage) {
        return Err(GitChildError::SpawnFailed);
    }
    let (args, overlay) = github_clone_command(repository, stage, destination);
    let child = ChildSpec::new("git", stage).args(args).env(
        std::env::vars_os().collect(),
        EnvPolicy::Clear {
            allow: CLONE_ENV_ALLOW,
            overlay,
        },
    );
    run(child, None, timeout)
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

#[cfg(unix)]
mod held;
#[cfg(test)]
#[path = "git_child/tests.rs"]
mod tests;
#[cfg(unix)]
pub use held::{
    configure_git_in_held_directory, inherit_mutation_locks, run_git_in_held_directory,
    run_git_in_held_directory_capped, with_mutation_locks,
};
