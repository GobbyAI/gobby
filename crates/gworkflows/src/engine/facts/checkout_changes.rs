//! The Git calls that answer which files of a checkout changed.

use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitOutput};

use super::FactReads;

const TIMEOUT: Duration = Duration::from_secs(10);

/// One question about a checkout's changed files. Every answer is NUL-terminated.
#[derive(Clone, Copy, Debug)]
pub enum CheckoutChanges<'a> {
    /// `git status` porcelain v1 records of these literal paths, untracked files included.
    Status(&'a [&'a str]),
    /// The names of tracked paths that differ from HEAD.
    AgainstHead,
    /// The names of tracked paths whose files differ from the index, from the checkout root.
    /// These Git pathspecs, magic included and relative to `cwd`, narrow it unless empty.
    Unstaged(&'a [&'a str]),
}

/// Answers `changes` with Git in `cwd`, through [`FactReads::git`].
pub async fn git_changed_paths(
    reads: &(impl FactReads + ?Sized),
    cwd: &str,
    changes: CheckoutChanges<'_>,
) -> Result<GitOutput, GitChildError> {
    let (mut args, paths) = match changes {
        CheckoutChanges::Status(paths) => (
            vec![
                "-c",
                "core.fsmonitor=false",
                "--literal-pathspecs",
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
            ],
            paths,
        ),
        CheckoutChanges::AgainstHead => (
            vec![
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
                "diff",
                "HEAD",
                "--name-only",
                "-z",
                "--diff-filter=ACDMRTUXB",
            ],
            &[][..],
        ),
        CheckoutChanges::Unstaged(pathspecs) => (
            vec![
                "diff",
                "--name-only",
                "--no-renames",
                "--no-relative",
                "--ignore-submodules=none",
                "-z",
            ],
            pathspecs,
        ),
    };
    if !paths.is_empty() {
        args.push("--");
        args.extend_from_slice(paths);
    }
    reads.git(cwd, &args, TIMEOUT).await
}

/// Names the paths of the checkout at `root` that a Git operation left conflicted, through
/// [`FactReads::git`].
pub async fn git_conflicted_paths(
    reads: &(impl FactReads + ?Sized),
    root: &str,
) -> Result<GitOutput, GitChildError> {
    let args = [
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
        "diff",
        "--name-only",
        "-z",
        "--diff-filter=U",
    ];
    reads.git(root, &args, TIMEOUT).await
}
