//! Git effects in an admitted checkout, independent of merge-resolution rows.

use std::future::Future;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use gobby_core::git_child::{GitExit, GitOutput};

use super::GitVerificationError;
use super::repository::Repository;

mod clone_transfer;
mod push;
pub use clone_transfer::TemporaryRef;

/// A caller's authority over the checkout for the duration of one request.
pub trait CheckoutAuthority: Sync {
    /// An authority check's failure, owned by the caller.
    type Error: Send;

    /// Verify the captured authority, without retaining a database lock.
    fn check(&self) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Failure to dispatch or determine the outcome of a Git effect.
#[derive(Debug)]
pub enum ChangeError<E> {
    /// The checkout or command was refused before dispatch.
    Refused(GitVerificationError),
    /// The caller lost authority before dispatch.
    Denied(E),
    /// The child ran, but its effects or the caller's subsequent authority are uncertain.
    Unsettled,
}

/// A push refused before network or local repository dispatch.
#[derive(Debug)]
pub enum PushError<E> {
    /// Checkout validation, authority or the command outcome failed.
    Change(ChangeError<E>),
    /// The supplied remote is not configured.
    MissingRemote,
    /// The configured destination is outside the approved transports or contains credentials.
    RefusedRemote,
}

/// The local Git mutations used by a checkout landing.
pub enum Change<'a> {
    /// Switch to an existing local branch.
    Switch(&'a str),
    /// Merge a pinned commit and create a merge commit when needed.
    Merge(&'a str),
    /// Fast-forward to a pinned commit.
    FastForward(&'a str),
    /// Abort a merge with the given original head and merge head.
    AbortMerge {
        original: &'a str,
        incoming: &'a str,
    },
    /// Stash only `.gobby` paths, with a marker identifying the operation.
    StashGobby(&'a str),
    /// Reapply a stash by object ID, restoring its index entries.
    ApplyStash(&'a str),
}

/// A checked-out Git root held by directory identity across reads and writes.
pub struct GuardedCheckout(Repository);

impl GuardedCheckout {
    /// Hold and verify a canonical, admitted checkout for a bounded operation.
    pub async fn open(root: &Path, timeout: Duration) -> Result<Self, GitVerificationError> {
        Repository::open(root, timeout).await.map(Self)
    }

    /// Hold a checkout for a local merge with Git's data-only attributes.
    pub async fn open_landing(
        root: &Path,
        timeout: Duration,
    ) -> Result<Self, GitVerificationError> {
        Repository::open_landing(root, timeout).await.map(Self)
    }

    /// Require both checkouts to share Git's common repository directory.
    pub fn owns_repository_of(&self, other: &Self) -> bool {
        self.0.owns_repository_of(&other.0)
    }

    /// The inode shared by every held checkout of this Git repository.
    pub async fn repository_id(&self) -> Result<(u64, u64), GitVerificationError> {
        let dir = self.0.common_directory().await?;
        let metadata = dir
            .metadata()
            .map_err(|_| GitVerificationError::RefusedCheckout)?;
        self.current()?;
        Ok((metadata.dev(), metadata.ino()))
    }

    /// Verify the checkout still identifies the held repository.
    pub fn current(&self) -> Result<(), GitVerificationError> {
        self.0.current()
    }

    /// Give recovery a bounded Git budget without reopening the held checkout.
    pub fn reserve_recovery(&self) {
        self.0.reserve_recovery(Duration::from_secs(30));
    }

    /// Read the branch currently checked out.
    pub async fn branch(&self) -> Result<String, GitVerificationError> {
        self.0.branch().await
    }

    /// Read the object ID for a ref.
    pub async fn oid(&self, reference: &str) -> Result<String, GitVerificationError> {
        self.0.oid(reference).await
    }

    /// Read the index as NUL-separated staged entries.
    pub async fn index(&self) -> Result<String, GitVerificationError> {
        self.0.index().await
    }

    /// Staged entries with assume-unchanged and skip-worktree tags, excluding stat cache data.
    pub async fn index_entries(&self) -> Result<String, GitVerificationError> {
        self.0.text(&["ls-files", "-v", "--stage", "-z"]).await
    }

    /// Read the NUL-separated records of Git porcelain v1 status.
    pub async fn status(&self) -> Result<Vec<String>, GitVerificationError> {
        self.0.status().await
    }

    /// Refuse an in-progress Git operation or dirty working tree.
    pub async fn idle(&self) -> Result<(), GitVerificationError> {
        self.0.idle().await
    }

    /// Refuse an in-progress Git operation while permitting dirty files.
    pub async fn no_operation(&self) -> Result<(), GitVerificationError> {
        self.0.no_operation().await
    }

    /// Read the paths with unresolved index entries.
    pub async fn conflict_paths(&self) -> Result<Vec<String>, GitVerificationError> {
        self.0.conflict_paths().await
    }

    /// Read local staged paths, including both halves of moves.
    pub async fn staged_paths(&self) -> Result<Vec<String>, GitVerificationError> {
        self.paths(&["--cached"]).await
    }

    /// Read the paths modified by the incoming side of a merge.
    pub async fn incoming_paths(
        &self,
        incoming: &str,
    ) -> Result<Vec<String>, GitVerificationError> {
        checked_oid(incoming)?;
        self.paths(&[&format!("HEAD...{incoming}")]).await
    }

    async fn paths(&self, diff: &[&str]) -> Result<Vec<String>, GitVerificationError> {
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--name-only",
            "-z",
        ];
        args.extend_from_slice(diff);
        Ok(self
            .0
            .text(&args)
            .await?
            .split_terminator('\0')
            .map(str::to_owned)
            .collect())
    }

    /// Find the stash created with the given unique operation marker.
    pub async fn stash_by_marker(
        &self,
        marker: &str,
    ) -> Result<Option<String>, GitVerificationError> {
        let entries = self
            .0
            .text(&["stash", "list", "--format=%H%x00%gs"])
            .await?;
        for entry in entries.lines() {
            if let Some((oid, subject)) = entry.split_once('\0')
                && subject.ends_with(marker)
            {
                checked_oid(oid)?;
                return Ok(Some(oid.to_owned()));
            }
        }
        Ok(None)
    }

    /// Check a pinned incoming commit against the checkout's config, attributes and symlinks.
    pub async fn preflight(&self, incoming: &str) -> Result<(), GitVerificationError> {
        checked_oid(incoming)?;
        self.0.landing_preflight(incoming).await
    }

    /// Read whether one held commit is an ancestor of another.
    pub async fn is_ancestor(
        &self,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, GitVerificationError> {
        checked_oid(ancestor)?;
        checked_oid(descendant)?;
        match self
            .0
            .run(&["merge-base", "--is-ancestor", ancestor, descendant])
            .await?
            .status
        {
            GitExit::Code(0) => Ok(true),
            GitExit::Code(1) => Ok(false),
            _ => Err(GitVerificationError::ExecutionUnavailable),
        }
    }

    /// Recheck checkout safety and authority around a single Git write.
    pub async fn change<A: CheckoutAuthority>(
        &self,
        authority: &A,
        change: Change<'_>,
    ) -> Result<GitOutput, ChangeError<A::Error>> {
        self.change_checked(authority, change, None, None).await
    }

    /// Apply a landing effect only while HEAD still names the expected starting commit.
    pub async fn change_at<A: CheckoutAuthority>(
        &self,
        authority: &A,
        change: Change<'_>,
        expected_head: &str,
        reflog: Option<&str>,
    ) -> Result<GitOutput, ChangeError<A::Error>> {
        self.change_checked(authority, change, Some(expected_head), reflog)
            .await
    }

    async fn change_checked<A: CheckoutAuthority>(
        &self,
        authority: &A,
        change: Change<'_>,
        expected_head: Option<&str>,
        reflog: Option<&str>,
    ) -> Result<GitOutput, ChangeError<A::Error>> {
        let merge_target = match &change {
            Change::Merge(incoming) | Change::FastForward(incoming) => Some(*incoming),
            _ => None,
        };
        let args = self.prepare(change).await.map_err(ChangeError::Refused)?;
        if let Some(expected) = expected_head
            && self.oid("HEAD").await.as_deref() != Ok(expected)
        {
            return Err(ChangeError::Refused(GitVerificationError::RefusedCheckout));
        }
        authority.check().await.map_err(ChangeError::Denied)?;
        if let Some(incoming) = merge_target {
            self.0
                .recheck_merge_attributes(incoming)
                .await
                .map_err(ChangeError::Refused)?;
        }
        let result = if let Some(marker) = reflog {
            self.0
                .run_with_env(
                    &args,
                    &[("GIT_REFLOG_ACTION", std::ffi::OsStr::new(marker))],
                )
                .await
        } else {
            self.0.run(&args).await
        };
        authority
            .check()
            .await
            .map_err(|_| ChangeError::Unsettled)?;
        result.map_err(|_| ChangeError::Unsettled)
    }

    async fn prepare<'a>(&self, change: Change<'a>) -> Result<Vec<&'a str>, GitVerificationError> {
        self.0.verify().await?;
        Ok(match change {
            Change::Switch(branch) => {
                if branch.starts_with('-') {
                    return Err(GitVerificationError::RefusedCommand);
                }
                let reference = format!("refs/heads/{branch}");
                self.0.text(&["check-ref-format", &reference]).await?;
                let oid = self.0.oid(&reference).await?;
                self.preflight(&oid).await?;
                self.no_operation().await?;
                vec!["switch", "--no-guess", branch]
            }
            Change::Merge(oid) | Change::FastForward(oid) => {
                self.preflight(oid).await?;
                self.no_operation().await?;
                let mode = if matches!(change, Change::Merge(_)) {
                    "--no-ff"
                } else {
                    "--ff-only"
                };
                vec!["merge", "--no-edit", mode, "--", oid]
            }
            Change::AbortMerge { original, incoming } => {
                self.0.merge_identity(original, incoming).await?;
                vec!["merge", "--abort"]
            }
            Change::StashGobby(marker) => {
                self.no_operation().await?;
                vec![
                    "stash",
                    "push",
                    "--keep-index",
                    "-m",
                    marker,
                    "--",
                    ".gobby",
                ]
            }
            Change::ApplyStash(oid) => {
                checked_oid(oid)?;
                vec!["stash", "apply", "--index", oid]
            }
        })
    }
}

fn checked_oid(oid: &str) -> Result<(), GitVerificationError> {
    if matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(GitVerificationError::RefusedCommand)
    }
}
