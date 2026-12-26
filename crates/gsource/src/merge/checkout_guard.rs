//! Git effects in an admitted checkout, independent of merge-resolution rows.

use std::ffi::OsStr;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use gobby_core::git_child::{GitExit, GitOutput};

use super::GitVerificationError;
use super::repository::Repository;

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
    /// A concurrent stash changed the reflog index during a drop. The object is recoverable.
    StashDisplaced(String),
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

    /// Require both checkouts to share Git's common repository directory.
    pub fn owns_repository_of(&self, other: &Self) -> bool {
        self.0.owns_repository_of(&other.0)
    }

    /// Verify the checkout still identifies the held repository.
    pub fn current(&self) -> Result<(), GitVerificationError> {
        self.0.current()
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

    /// Drop the identified stash and verify the reflog entry Git actually removed.
    pub async fn drop_stash<A: CheckoutAuthority>(
        &self,
        authority: &A,
        oid: &str,
    ) -> Result<(), ChangeError<A::Error>> {
        self.0.verify().await.map_err(ChangeError::Refused)?;
        checked_oid(oid).map_err(ChangeError::Refused)?;
        let entries = self
            .0
            .text(&["stash", "list", "--format=%gd%x00%H"])
            .await
            .map_err(ChangeError::Refused)?;
        let position = entries
            .lines()
            .find_map(|entry| {
                let (position, found) = entry.split_once('\0')?;
                (found == oid).then_some(position)
            })
            .ok_or(ChangeError::Unsettled)?;
        authority.check().await.map_err(ChangeError::Denied)?;
        let outcome = self.0.run(&["stash", "drop", position]).await;
        let removed = outcome
            .as_ref()
            .ok()
            .and_then(|output| {
                if output.status != GitExit::Code(0) {
                    return None;
                }
                std::str::from_utf8(&output.stdout)
                    .ok()?
                    .trim_end()
                    .strip_suffix(')')?
                    .rsplit_once('(')
                    .map(|(_, oid)| oid)
            })
            .filter(|oid| checked_oid(oid).is_ok());
        let current_authority = authority.check().await;
        match removed {
            Some(removed) if removed != oid => Err(ChangeError::StashDisplaced(removed.to_owned())),
            Some(_) if current_authority.is_ok() => Ok(()),
            _ => Err(ChangeError::Unsettled),
        }
    }

    /// Check a pinned incoming commit against the checkout's config, attributes and symlinks.
    pub async fn preflight(&self, incoming: &str) -> Result<(), GitVerificationError> {
        checked_oid(incoming)?;
        self.0.preflight(incoming).await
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
        let args = self.prepare(change).await.map_err(ChangeError::Refused)?;
        authority.check().await.map_err(ChangeError::Denied)?;
        let result = self.0.run(&args).await;
        authority
            .check()
            .await
            .map_err(|_| ChangeError::Unsettled)?;
        result.map_err(|_| ChangeError::Unsettled)
    }

    /// Publish one local branch to one named remote branch using an approved transport.
    pub async fn push<A: CheckoutAuthority>(
        &self,
        authority: &A,
        remote: &str,
        source: &str,
        target: &str,
        force_with_lease: bool,
    ) -> Result<GitOutput, PushError<A::Error>> {
        let source = format!("refs/heads/{source}");
        let target = format!("refs/heads/{target}");
        let remote_ref = format!("refs/remotes/{remote}/check");
        self.0
            .verify()
            .await
            .map_err(|e| PushError::Change(ChangeError::Refused(e)))?;
        for reference in [&source, &target, &remote_ref] {
            self.0
                .text(&["check-ref-format", reference])
                .await
                .map_err(|e| PushError::Change(ChangeError::Refused(e)))?;
        }
        let key = format!("remote.{remote}.url");
        let configured = self
            .0
            .run(&[
                "config",
                "--local",
                "--no-includes",
                "--null",
                "--get-all",
                &key,
            ])
            .await
            .map_err(|e| PushError::Change(ChangeError::Refused(e)))?;
        if configured.status == GitExit::Code(1) {
            return Err(PushError::MissingRemote);
        }
        if configured.status != GitExit::Code(0) {
            return Err(PushError::RefusedRemote);
        }
        let url = std::str::from_utf8(&configured.stdout)
            .ok()
            .and_then(|value| value.strip_suffix('\0'))
            .ok_or(PushError::RefusedRemote)?;
        let transport = push_transport(url).ok_or(PushError::RefusedRemote)?;
        let refspec = format!("{source}:{target}");
        let mut args = vec![
            "push",
            "--no-verify",
            "--no-follow-tags",
            "--recurse-submodules=no",
        ];
        if force_with_lease {
            args.push("--force-with-lease");
        }
        args.extend(["--", remote, &refspec]);
        authority
            .check()
            .await
            .map_err(|e| PushError::Change(ChangeError::Denied(e)))?;
        let result = self.0.run_with_env(&args, &[
            ("GIT_ALLOW_PROTOCOL", OsStr::new(transport)),
            ("GIT_SSH_COMMAND", OsStr::new("ssh -F /dev/null -oBatchMode=yes -oStrictHostKeyChecking=yes -oForwardAgent=no")),
            ("GIT_SSH_VARIANT", OsStr::new("ssh")),
        ]).await;
        authority
            .check()
            .await
            .map_err(|_| PushError::Change(ChangeError::Unsettled))?;
        let mut output = result.map_err(|_| PushError::Change(ChangeError::Unsettled))?;
        if output.status == GitExit::Signaled {
            return Err(PushError::Change(ChangeError::Unsettled));
        }
        if transport != "file" {
            output.stdout.clear();
            output.stderr = if output.status == GitExit::Code(0) {
                Vec::new()
            } else {
                b"Git push failed for the approved remote\n".to_vec()
            };
        }
        Ok(output)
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

fn push_transport(url: &str) -> Option<&'static str> {
    if url.contains(['\0', '\r', '\n', '\t', '?', '#', '\\']) {
        return None;
    }
    if let Some(path) = url.strip_prefix("file://") {
        let path = Path::new(path);
        if path.is_absolute()
            && !url.contains(['@', '%'])
            && path.canonicalize().is_ok_and(|canonical| canonical == path)
            && path.join("objects").is_dir()
            && path.join("HEAD").is_file()
            && path.join(".git").symlink_metadata().is_err()
        {
            return Some("file");
        }
        return None;
    }
    if let Some(rest) = url.strip_prefix("https://") {
        let (host, _) = rest.split_once('/')?;
        return (!host.is_empty() && !host.contains(['@', '%', ' '])).then_some("https");
    }
    if let Some(rest) = url.strip_prefix("ssh://") {
        let (authority, _) = rest.split_once('/')?;
        if authority.contains(['%', ' ']) {
            return None;
        }
        let host = if let Some((user, host)) = authority.split_once('@') {
            if user.is_empty()
                || user.starts_with('-')
                || !user
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            {
                return None;
            }
            host
        } else {
            authority
        };
        return (!host.is_empty() && !host.starts_with('-') && !host.contains('@'))
            .then_some("ssh");
    }
    None
}
