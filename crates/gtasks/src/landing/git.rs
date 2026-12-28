//! The Git steps of a landing (`src/gobby/tasks/land_commit.py:111-197`).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::py_strip;
use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};

/// `DaemonGit.run`'s default deadline.
const TIMEOUT: Duration = Duration::from_secs(10);
const LANDING_TIMEOUT: Duration = Duration::from_secs(120);

/// `LandingGitError`: a Git read or write failed before a landing could be proved.
pub(super) struct GitError(pub(super) String);

/// One finished command. `code` is `None` when Git did not start or ran out of time.
pub(super) struct Ran {
    pub(super) code: Option<i32>,
    pub(super) timed_out: bool,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

impl Ran {
    pub(super) fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// A computed merge. A conflicted one keeps its tree and Git's report.
pub(super) struct Merged {
    pub(super) clean: bool,
    pub(super) report: String,
}

impl Merged {
    pub(super) fn tree(&self) -> &str {
        self.report.split('\n').next().unwrap_or_default()
    }
}

/// Runs each command with its subcommand first.
#[derive(Clone)]
pub(super) struct Git(pub(super) Arc<DaemonGit>);

impl Git {
    pub(super) async fn run(&self, cwd: &Path, args: &[&str]) -> Ran {
        finish(&self.0, GitRequest::new(cwd, args.iter().copied(), TIMEOUT)).await
    }

    /// `git merge --ff-only`, named in the reflog by `action`. `LC_ALL` keeps the messages the
    /// refusals match in English.
    pub(super) async fn fast_forward(&self, main: &Path, target: &str, action: &str) -> Ran {
        let git = self.0.with_variables([
            ("LC_ALL", "C"),
            ("GOBBY_LAND_COMMIT", "1"),
            ("GIT_REFLOG_ACTION", action),
        ]);
        // A killed Git can strand its reference transaction lock. Keep the bounded worker
        // alive through runtime teardown so the next landing can use the reflog.
        let request = GitRequest::new(main, ["merge", "--ff-only", target], LANDING_TIMEOUT)
            .finish_after_drop();
        finish(&git, request).await
    }

    pub(super) async fn text(&self, cwd: &Path, args: &[&str]) -> Result<String, GitError> {
        let ran = self.run(cwd, args).await;
        if !ran.ok() {
            return Err(GitError(format!("git {}: {}", args.join(" "), ran.stderr)));
        }
        Ok(py_strip(&ran.stdout).to_owned())
    }

    pub(super) async fn resolve(&self, cwd: &Path, revision: &str) -> Option<String> {
        let commit = format!("{revision}^{{commit}}");
        self.text(cwd, &["rev-parse", "--verify", "--end-of-options", &commit])
            .await
            .ok()
    }

    pub(super) async fn ancestor(
        &self,
        cwd: &Path,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, GitError> {
        let args = ["merge-base", "--is-ancestor", ancestor, descendant];
        let ran = self.run(cwd, &args).await;
        match ran.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(GitError(format!(
                "could not compare {ancestor} and {descendant}: {}",
                ran.stderr
            ))),
        }
    }

    /// The checked-out branch, or `None` when HEAD is on none.
    pub(super) async fn branch(&self, cwd: &Path) -> Result<Option<String>, GitError> {
        let ran = self.run(cwd, &["symbolic-ref", "--quiet", "HEAD"]).await;
        match ran.code {
            Some(0) => Ok(py_strip(&ran.stdout)
                .strip_prefix("refs/heads/")
                .map(str::to_owned)),
            Some(1) => Ok(None),
            _ => Err(GitError(format!(
                "could not read main checkout branch: {}",
                ran.stderr
            ))),
        }
    }

    pub(super) async fn tip(&self, main: &Path, branch: &str) -> Result<String, GitError> {
        let tip = format!("refs/heads/{branch}^{{commit}}");
        self.text(main, &["rev-parse", "--verify", &tip]).await
    }

    pub(super) async fn paths(
        &self,
        main: &Path,
        base: &str,
        sha: &str,
    ) -> Result<BTreeSet<String>, GitError> {
        let args = ["diff", "-z", "--name-only", "--no-renames", base, sha];
        self.names(main, &args, "candidate paths").await
    }

    /// What a commit changed from its first parent, or everything in a root commit.
    pub(super) async fn commit_paths(
        &self,
        main: &Path,
        sha: &str,
    ) -> Result<BTreeSet<String>, GitError> {
        let args = [
            "diff-tree",
            "--root",
            "--first-parent",
            "--diff-merges=first-parent",
            "-r",
            "--no-renames",
            "--name-only",
            "-z",
            "--no-commit-id",
            sha,
        ];
        self.names(main, &args, "committed candidate paths").await
    }

    async fn names(
        &self,
        main: &Path,
        args: &[&str],
        what: &str,
    ) -> Result<BTreeSet<String>, GitError> {
        let ran = self.run(main, args).await;
        if !ran.ok() {
            return Err(GitError(format!("could not read {what}: {}", ran.stderr)));
        }
        Ok(ran
            .stdout
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Uses Git's virtual merge base, and keeps a conflicted tree for the path checks.
    pub(super) async fn merge_tree(
        &self,
        main: &Path,
        tip: &str,
        sha: &str,
    ) -> Result<Merged, GitError> {
        let ran = self
            .run(main, &["merge-tree", "--write-tree", tip, sha])
            .await;
        match ran.code {
            Some(code @ (0 | 1)) => Ok(Merged {
                clean: code == 0,
                report: ran.stdout,
            }),
            _ => Err(GitError(format!(
                "could not compute candidate merge tree: {}",
                ran.stderr
            ))),
        }
    }

    /// The candidate's paths in the merged `tree`. A conflicted tree can hold names that
    /// neither side has.
    pub(super) async fn candidate_paths(
        &self,
        main: &Path,
        tip: &str,
        sha: &str,
        tree: &str,
    ) -> Result<BTreeSet<String>, GitError> {
        let merged = self.paths(main, tip, tree).await?;
        let candidate = self.paths(main, tip, sha).await?;
        Ok(&merged & &candidate)
    }
}

async fn finish(git: &DaemonGit, request: GitRequest) -> Ran {
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    let (code, timed_out, stdout, stderr) = match git.run(request).await {
        GitOutcome::Exited {
            code,
            stdout,
            stderr,
        } => (Some(code), false, text(stdout), text(stderr)),
        GitOutcome::SpawnFailed(failure) => (None, false, String::new(), failure.to_string()),
        GitOutcome::TimedOut { stderr, .. } => (None, true, String::new(), stderr),
    };
    Ran {
        code,
        timed_out,
        stdout,
        stderr,
    }
}
