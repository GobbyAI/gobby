//! Typed Git facts about a local checkout, read without Git ever loading the checkout's own
//! configuration.
//!
//! [`Checkout::open`] holds the checkout root, verifies its `.git` marker and metadata identity,
//! and copies `HEAD`, the refs and the index through descriptor-relative no-follow opens into a
//! private snapshot directory whose `config` the daemon writes itself. Every Git command runs
//! against that snapshot with a cleared environment, so the checkout's config, includes, hooks,
//! filters and helpers are never consumed. Objects are read through the snapshot's own object
//! directory, which links only the verified store's packs and loose fan-out and holds no
//! alternates, and the seam returns counts, booleans and names only, never object content.

mod changes;
mod checkpoint;
mod snapshot;

use std::borrow::Cow;
use std::fs::File;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use tokio::process::Command;

use crate::files_home::Identity;
use crate::git_child::{run_git_in_held_directory, run_git_in_held_directory_capped};

pub use changes::ChangedPath;
pub use checkpoint::{
    CheckpointCommit, CheckpointRef, CheckpointRefError, CheckpointTree, CheckpointView,
    ImportedCheckpointObjects, ObjectImportError, ObjectImportFailure, TerminalBranchError,
    TerminalBranchUpdate, TerminalIndexError, TerminalIndexOriginal, TerminalIndexReceipt,
    TerminalRecoveryPlan, TerminalRecoveryPreparation,
};
pub use snapshot::HeldCheckoutGit;

/// The status family's deadline, as Python's worktree status gives each command.
const STATUS_TIMEOUT: Duration = Duration::from_secs(30);
/// The ref and ancestry family's deadline, as Python's merge-state reads give each command.
const REF_TIMEOUT: Duration = Duration::from_secs(10);
/// The most bytes the task-marker history read keeps from each pipe. Its subjects are repository
/// content, so one read must not hold an unbounded amount of it in the daemon. Python has no cap.
const HISTORY_CAP: u64 = 16 * 1024 * 1024;

/// The read cannot answer: the checkout failed verification, holds metadata the snapshot does
/// not carry, or Git failed or ran out of time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("checkout evidence is unavailable")]
pub struct Unavailable;

/// A no-follow observation of the Git metadata belonging to a held checkout directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutIdentity {
    root_path: PathBuf,
    root: Identity,
    marker: Identity,
    own: Identity,
    common: Identity,
    linked: bool,
}

/// Digests of the effective repository-local files admitted for a removal.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemovalConfig {
    common: [u8; 32],
    worktree: Option<[u8; 32]>,
}

impl CheckoutIdentity {
    /// Observe the Git metadata from the same held root used to read checkout content.
    pub fn observe(root_path: &Path, root: &File) -> Result<Self, Unavailable> {
        snapshot::observe(root_path, root).map_err(|_| Unavailable)
    }

    /// Observe the registered root without building a Git snapshot.
    pub fn at_path(root_path: &Path) -> Result<Self, Unavailable> {
        let root = crate::held_directory::open(root_path).map_err(|_| Unavailable)?;
        Self::observe(root_path, &root)
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    /// Persist the observed checkout and Git directories across an interrupted operation.
    pub fn directory_ids(&self) -> [(u64, u64); 4] {
        [self.root, self.marker, self.own, self.common].map(|id| (id.dev, id.ino))
    }

    pub fn is_current(&self) -> bool {
        Self::at_path(&self.root_path).ok().as_ref() == Some(self)
    }

    pub fn removal_config(&self) -> Result<RemovalConfig, Unavailable> {
        snapshot::removal_config(self).map_err(|_| Unavailable)
    }

    /// The registered root owns this common directory through its own `.git` directory.
    pub fn owns_common_directory_of(&self, validated: &Self) -> bool {
        !self.linked && self.common == validated.common
    }
}

/// Commits on each side of `reference...HEAD`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AheadBehind {
    pub ahead: u64,
    pub behind: u64,
}

/// A verified snapshot of one checkout's Git metadata.
#[derive(Debug)]
pub struct Checkout {
    root_path: PathBuf,
    root: File,
    marker: Identity,
    objects: PathBuf,
    objects_identity: Identity,
    verified: Option<CheckoutIdentity>,
    snapshot: tempfile::TempDir,
    current_branch: String,
    holds_gitlink: bool,
    oid_hex_len: usize,
}

impl Checkout {
    /// Opens the checkout at `root` and takes its snapshot.
    pub async fn open(root: &Path) -> Result<Self, Unavailable> {
        Self::open_snapshot(root.to_owned(), None, false).await
    }

    /// Open a history snapshot suitable for unattended removal. Legacy grafts cause refusal.
    pub async fn open_for_expiry(root: &Path) -> Result<Self, Unavailable> {
        Self::open_snapshot(root.to_owned(), None, true).await
    }

    /// Read history only from metadata whose identity matches the earlier observation.
    pub async fn open_verified(identity: &CheckoutIdentity) -> Result<Self, Unavailable> {
        Self::open_snapshot(identity.root_path.clone(), Some(identity.clone()), false).await
    }

    async fn open_snapshot(
        root: PathBuf,
        verified: Option<CheckoutIdentity>,
        strict_history: bool,
    ) -> Result<Self, Unavailable> {
        tokio::task::spawn_blocking(move || snapshot::take(root, verified, strict_history))
            .await
            .map_err(|_| Unavailable)?
            .map_err(|_| Unavailable)
    }

    /// The branch `HEAD` names, or the empty string when `HEAD` is detached, as
    /// `git branch --show-current` prints it.
    pub fn current_branch(&self) -> &str {
        &self.current_branch
    }

    /// Whether a tracked file differs from the index in the worktree: the second column of
    /// `git status --porcelain`. Unavailable when the index holds a gitlink, whose submodule
    /// the read does not enter.
    pub async fn has_uncommitted(&self) -> Result<bool, Unavailable> {
        let stdout = self
            .porcelain_status("--untracked-files=no", STATUS_TIMEOUT)
            .await?;
        Ok(stdout
            .split(|&byte| byte == 0)
            .filter(|record| !record.is_empty())
            .any(|record| {
                record
                    .get(1)
                    .is_some_and(|&column| column != b' ' && column != b'?')
            }))
    }

    /// Hold the checkout used to observe repository-relative paths with pending changes.
    pub async fn dirty_paths(&self, timeout: Duration) -> Result<(File, Vec<String>), Unavailable> {
        let stdout = self
            .porcelain_status("--untracked-files=all", timeout)
            .await?;
        let root = self.root.try_clone().map_err(|_| Unavailable)?;
        let paths = changes::status_records(&stdout)?
            .into_iter()
            .map(|change| String::from_utf8(change.path).map_err(|_| Unavailable))
            .collect::<Result<_, _>>()?;
        Ok((root, paths))
    }

    /// Whether recursive removal could discard local files, including ignored files.
    pub async fn has_unsaved_files(&self) -> Result<bool, Unavailable> {
        if self.holds_gitlink {
            return Err(Unavailable);
        }
        let status = success(
            self.run(
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--ignored=matching",
                    "--no-renames",
                    "--ignore-submodules=all",
                ],
                STATUS_TIMEOUT,
            )
            .await?,
        )?;
        Ok(!status.is_empty())
    }

    /// Resolve a direct local branch to a commit from the admitted snapshot.
    pub async fn local_branch_commit(&self, branch: &str) -> Result<String, Unavailable> {
        let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let reference = format!("refs/heads/{branch}");
        success(
            self.run(&["check-ref-format", &reference], REF_TIMEOUT)
                .await?,
        )?;
        if self
            .run(&["symbolic-ref", "--quiet", &reference], REF_TIMEOUT)
            .await?
            .status
            .code()
            != Some(1)
        {
            return Err(Unavailable);
        }
        let commit = format!("{reference}^{{commit}}");
        let bytes = success(
            self.run(
                &["rev-parse", "--verify", "--end-of-options", &commit],
                REF_TIMEOUT,
            )
            .await?,
        )?;
        let oid = std::str::from_utf8(&bytes).map_err(|_| Unavailable)?.trim();
        self.is_full_oid(oid)
            .then(|| oid.to_owned())
            .ok_or(Unavailable)
    }

    /// Prove that a recorded local branch is absent in the admitted checkout.
    pub async fn local_branch_absent(&self, branch: &str) -> Result<bool, Unavailable> {
        if branch.starts_with("refs/") {
            return Err(Unavailable);
        }
        let reference = format!("refs/heads/{branch}");
        success(
            self.run(&["check-ref-format", &reference], REF_TIMEOUT)
                .await?,
        )?;
        // Git can report a dangling symbolic ref as absent. Keep any exact loose ref
        // entry in the private snapshot before asking Git about packed refs.
        let loose = self.snapshot.path().join(&reference);
        let metadata = tokio::time::timeout(REF_TIMEOUT, tokio::fs::symlink_metadata(loose))
            .await
            .map_err(|_| Unavailable)?;
        match metadata {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(_) => return Err(Unavailable),
        }
        match self
            .run(
                &["show-ref", "--verify", "--quiet", &reference],
                REF_TIMEOUT,
            )
            .await?
            .status
            .code()
        {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(Unavailable),
        }
    }

    /// Whether the clone holds a stash or a local branch or tag beyond the given commit.
    pub async fn has_unsaved_clone_refs(&self, base: &str) -> Result<bool, Unavailable> {
        if !self.is_full_oid(base) {
            return Err(Unavailable);
        }
        let refs = success(
            self.run(
                &[
                    "for-each-ref",
                    "--format=%(refname) %(objecttype) %(*objecttype)",
                    "refs/stash",
                    "refs/tags",
                ],
                REF_TIMEOUT,
            )
            .await?,
        )?;
        // An ancestry query can omit a tag that does not name a commit.
        for line in std::str::from_utf8(&refs).map_err(|_| Unavailable)?.lines() {
            let (reference, kinds) = line.split_once(' ').ok_or(Unavailable)?;
            if reference.starts_with("refs/stash")
                || !matches!(kinds.trim(), "commit" | "tag commit")
            {
                return Ok(true);
            }
        }
        let unmerged = success(
            self.run(
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    &format!("--no-merged={base}"),
                    "refs/heads",
                    "refs/tags",
                ],
                REF_TIMEOUT,
            )
            .await?,
        )?;
        Ok(!unmerged.is_empty())
    }

    async fn porcelain_status(
        &self,
        untracked: &str,
        timeout: Duration,
    ) -> Result<Vec<u8>, Unavailable> {
        if self.holds_gitlink {
            return Err(Unavailable);
        }
        success(
            self.run(
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    untracked,
                    "--no-renames",
                    "--ignore-submodules=all",
                ],
                timeout,
            )
            .await?,
        )
    }

    /// `git rev-list --count --left-right reference...HEAD`.
    pub async fn ahead_behind(&self, reference: &str) -> Result<AheadBehind, Unavailable> {
        let range = format!("{reference}...HEAD");
        let output = self
            .run(
                &[
                    "rev-list",
                    "--count",
                    "--left-right",
                    "--end-of-options",
                    &range,
                ],
                STATUS_TIMEOUT,
            )
            .await?;
        let stdout = String::from_utf8(success(output)?).map_err(|_| Unavailable)?;
        let (behind, ahead) = stdout.trim().split_once('\t').ok_or(Unavailable)?;
        Ok(AheadBehind {
            ahead: ahead.parse().map_err(|_| Unavailable)?,
            behind: behind.parse().map_err(|_| Unavailable)?,
        })
    }

    /// `git merge-base --is-ancestor ancestor descendant`.
    pub async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, Unavailable> {
        let output = self
            .run(
                &[
                    "merge-base",
                    "--is-ancestor",
                    "--end-of-options",
                    ancestor,
                    descendant,
                ],
                REF_TIMEOUT,
            )
            .await?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(Unavailable),
        }
    }

    /// Check a full commit object ID against this snapshot's HEAD.
    pub async fn is_exact_commit_ancestor_of_head(&self, oid: &str) -> Result<bool, Unavailable> {
        if !self.is_full_oid(oid) {
            return Ok(false);
        }
        // A quiet exit 1 from the existence check means this candidate is absent.
        // An existing object still needs to pass the type check, which can detect corruption.
        let exists = self
            .run(&["cat-file", "-e", "--", oid], REF_TIMEOUT)
            .await?;
        if !exists.stderr.is_empty() || !exists.stdout.is_empty() {
            return Err(Unavailable);
        }
        match exists.status.code() {
            Some(0) => {}
            Some(1) => return Ok(false),
            _ => return Err(Unavailable),
        }
        let output = self
            .run(&["cat-file", "-t", "--", oid], REF_TIMEOUT)
            .await?;
        if !output.status.success() || !output.stderr.is_empty() {
            return Err(Unavailable);
        }
        if output.stdout != b"commit\n" {
            return Ok(false);
        }
        self.is_ancestor(oid, "HEAD").await
    }

    /// Expand a unique hexadecimal object prefix. Full IDs pass through without a lookup.
    pub async fn expand_object_id<'a>(
        &self,
        oid: &'a str,
    ) -> Result<Option<Cow<'a, str>>, Unavailable> {
        // Git requires four hexadecimal digits to disambiguate an object prefix.
        if !(4..=self.oid_hex_len).contains(&oid.len())
            || !oid.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Ok(None);
        }
        if oid.len() == self.oid_hex_len {
            return Ok(Some(Cow::Borrowed(oid)));
        }

        let disambiguate = format!("--disambiguate={oid}");
        let output = self.run(&["rev-parse", &disambiguate], REF_TIMEOUT).await?;
        if !output.status.success() || !output.stderr.is_empty() {
            return Err(Unavailable);
        }
        if output.stdout.is_empty() {
            return Ok(None);
        }
        let matches = std::str::from_utf8(&output.stdout)
            .map_err(|_| Unavailable)?
            .strip_suffix('\n')
            .ok_or(Unavailable)?;
        let mut full_id = None;
        for full in matches.split('\n') {
            if !self.is_full_oid(full) || !full[..oid.len()].eq_ignore_ascii_case(oid) {
                return Err(Unavailable);
            }
            if full_id.replace(full).is_some() {
                return Ok(None);
            }
        }
        Ok(full_id.map(|full| Cow::Owned(full.to_owned())))
    }

    fn is_full_oid(&self, oid: &str) -> bool {
        oid.len() == self.oid_hex_len && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    /// Full IDs of the commits reachable from `HEAD` whose subject starts with a task marker,
    /// `[<name>-#<seq>]` followed by whitespace. Subjects never leave this read. Lines are cut
    /// and whitespace is judged as Python's `str.splitlines` and `\s` do, which the plan
    /// validator this ports applies to the same `git log` output. Output past
    /// [`HISTORY_CAP`] on either pipe makes the read unavailable.
    pub async fn task_marked_commits(&self, seq: i64) -> Result<Vec<String>, Unavailable> {
        let marker = format!("-#{seq}]");
        let grep = format!("--grep={marker}");
        let output = self
            .run_capped(
                &[
                    "log",
                    "HEAD",
                    "--format=%H%x00%s",
                    "--fixed-strings",
                    &grep,
                    "--",
                ],
                REF_TIMEOUT,
                HISTORY_CAP,
            )
            .await?;
        let stdout = String::from_utf8(success(output)?).map_err(|_| Unavailable)?;
        let name_end = &marker[..marker.len() - 1];
        let mut commits = Vec::new();
        for record in stdout.split('\n').filter(|record| !record.is_empty()) {
            let line = record
                .split(is_python_line_break)
                .next()
                .unwrap_or_default();
            let Some((oid, subject)) = line.split_once('\0') else {
                continue;
            };
            if !self.is_full_oid(oid) {
                return Err(Unavailable);
            }
            let marked = subject
                .strip_prefix('[')
                .and_then(|rest| rest.split_once(']'))
                .is_some_and(|(name, tail)| {
                    name.len() > name_end.len()
                        && name.ends_with(name_end)
                        && tail.chars().next().is_some_and(is_python_space)
                });
            if marked {
                commits.push(oid.to_owned());
            }
        }
        Ok(commits)
    }

    /// `git for-each-ref --format=%(refname:short)`, one name per ref.
    pub async fn short_ref_names(&self) -> Result<Vec<String>, Unavailable> {
        let output = self
            .run(&["for-each-ref", "--format=%(refname:short)"], REF_TIMEOUT)
            .await?;
        let stdout = String::from_utf8(success(output)?).map_err(|_| Unavailable)?;
        Ok(stdout
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Runs `git args` against the snapshot in the held root, then confirms the checkout still
    /// is the one the snapshot was taken from.
    async fn run(&self, args: &[&str], timeout: Duration) -> Result<Output, Unavailable> {
        self.confirm()?;
        let root = OwnedFd::from(self.root.try_clone().map_err(|_| Unavailable)?);
        let output = run_git_in_held_directory(&root, self.command(args), timeout)
            .await
            .map_err(|_| Unavailable)?;
        self.confirm()?;
        Ok(output)
    }

    /// [`Checkout::run`] keeping at most `cap` bytes from each pipe; more is unavailable.
    async fn run_capped(
        &self,
        args: &[&str],
        timeout: Duration,
        cap: u64,
    ) -> Result<Output, Unavailable> {
        self.confirm()?;
        let root = OwnedFd::from(self.root.try_clone().map_err(|_| Unavailable)?);
        let output = run_git_in_held_directory_capped(&root, self.command(args), timeout, cap)
            .await
            .map_err(|_| Unavailable)?;
        self.confirm()?;
        Ok(output)
    }

    /// [`clean_git`] with the snapshot as its repository, so the checkout's own config is never
    /// read.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = clean_git();
        command
            .env("GIT_DIR", self.snapshot.path())
            .env("GIT_WORK_TREE", ".")
            .args(args);
        command
    }

    /// The root still names the held directory, its `.git` marker is the one verified at open,
    /// and the object directory path still names the verified object directory.
    fn confirm(&self) -> Result<(), Unavailable> {
        let same = crate::held_directory::still_names(&self.root_path, &self.root)
            && snapshot::marker_identity(&self.root).ok() == Some(self.marker)
            && snapshot::path_identity(&self.objects).ok() == Some(self.objects_identity)
            && self.verified.as_ref().is_none_or(|expected| {
                CheckoutIdentity::observe(&self.root_path, &self.root)
                    .ok()
                    .as_ref()
                    == Some(expected)
            });
        same.then_some(()).ok_or(Unavailable)
    }
}

/// A Git process with ambient configuration, hooks, lazy fetching and replacement refs disabled.
/// Callers must still validate repository-local configuration before acting on a live checkout.
pub fn clean_git() -> Command {
    let mut command = Command::new("git");
    command
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "--no-optional-locks",
            "--no-replace-objects",
            "--literal-pathspecs",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.useReplaceRefs=false",
        ]);
    command
}

/// The characters Python's `str.splitlines` breaks a line at, besides `\n`.
fn is_python_line_break(c: char) -> bool {
    matches!(
        c,
        '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Python's `\s` on text: Unicode whitespace plus the separators `\x1c` to `\x1f`.
fn is_python_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

fn success(output: Output) -> Result<Vec<u8>, Unavailable> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(Unavailable)
    }
}

#[cfg(test)]
#[path = "git_checkout/tests.rs"]
mod tests;
