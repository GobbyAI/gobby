//! Unattended removal uses the admitted Git view with repository configuration excluded.

use std::path::Path;
use std::time::Instant;

use gobby_agents::effects::{LocalRemoveOutcome, LocalWorkspaceRemove};

pub(super) struct MergeProof(pub(super) Option<BranchProof>);

pub(super) enum MergeRefusal {
    Unproven,
    #[cfg(unix)]
    LandingUnavailable,
    #[cfg(unix)]
    DirtyWorktree,
    #[cfg(unix)]
    BranchNotMerged,
}

impl MergeRefusal {
    pub(super) fn outcome(self) -> LocalRemoveOutcome {
        match self {
            Self::Unproven => super::refused(
                "Cannot prove that all checkout work is saved and merged",
                "checkout_expiry_unproven",
            ),
            #[cfg(unix)]
            Self::LandingUnavailable => {
                super::refused("Landing branch unavailable", "merge_target_unresolvable")
            }
            #[cfg(unix)]
            Self::DirtyWorktree => super::dirty(gobby_agents::effects::WorkspaceMode::Worktree),
            #[cfg(unix)]
            Self::BranchNotMerged => super::refused(
                "Worktree branch is not merged",
                "branch_not_merged_into_target",
            ),
        }
    }
}

#[cfg(unix)]
impl From<gobby_core::git_checkout::Unavailable> for MergeRefusal {
    fn from(_: gobby_core::git_checkout::Unavailable) -> Self {
        Self::Unproven
    }
}

pub(super) struct BranchProof {
    source_ref: String,
    source_oid: String,
    target_ref: String,
    target_oid: String,
}

impl BranchProof {
    pub(super) fn branch_available(
        &self,
        repo: &Path,
        own_registration: Option<&str>,
        deadline: Instant,
    ) -> bool {
        branch_available(repo, &self.source_ref, own_registration, deadline)
    }

    pub(super) fn remove(&self, repo: &Path, deadline: Instant) -> Result<(), LocalRemoveOutcome> {
        if !self.branch_available(repo, None, deadline) {
            return Err(super::incomplete(
                "Worktree files were deleted, but branch occupancy could not be cleared. Resolve the remaining branch with ordinary worktree deletion.",
                "worktree_removal_incomplete",
                true,
            ));
        }
        let transaction = format!(
            "start\noption no-deref\nupdate {} {} {}\noption no-deref\ndelete {} {}\nprepare\ncommit\n",
            self.target_ref, self.target_oid, self.target_oid, self.source_ref, self.source_oid,
        );
        if !super::removal_git(
            repo,
            &["update-ref", "--no-deref", "--stdin"],
            Some(transaction.as_bytes()),
            deadline,
        )
        .is_some_and(|output| output.status == gobby_core::git_child::GitExit::Code(0))
        {
            return Err(super::incomplete(
                "Worktree files were deleted, but a branch changed or Git refused its removal. Resolve the remaining branch with ordinary worktree deletion.",
                "worktree_removal_incomplete",
                true,
            ));
        }
        Ok(())
    }
}

fn branch_available(
    repo: &Path,
    branch_ref: &str,
    own_registration: Option<&str>,
    deadline: Instant,
) -> bool {
    let Some(registrations) =
        removal_text(repo, &["worktree", "list", "--porcelain", "-z"], deadline)
    else {
        return false;
    };
    !registrations.is_empty()
        && registrations.split_terminator("\0\0").all(|entry| {
            let mut fields = entry.split('\0');
            let Some(registration) = fields.next() else {
                return false;
            };
            let Some(path) = registration.strip_prefix("worktree ") else {
                return false;
            };
            for field in fields {
                if field == "detached" {
                    return detached_branch_available(Path::new(path), branch_ref, deadline);
                }
                if let Some(attached) = field.strip_prefix("branch ") {
                    return attached != branch_ref || Some(registration) == own_registration;
                }
                if field == "bare" {
                    return true;
                }
            }
            false
        })
}

fn removal_text(repo: &Path, args: &[&str], deadline: Instant) -> Option<String> {
    let output = super::removal_git(repo, args, None, deadline)?;
    if output.status != gobby_core::git_child::GitExit::Code(0) {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn detached_branch_available(worktree: &Path, branch_ref: &str, deadline: Instant) -> bool {
    let Some(repo) = removal_text(worktree, &["rev-parse", "--absolute-git-dir"], deadline) else {
        return false;
    };
    let repo = Path::new(repo.strip_suffix('\n').unwrap_or(&repo));
    // Git treats an in-progress rebase or bisect as using the original branch.
    repo.is_absolute()
        && [
            "rebase-merge/head-name",
            "rebase-apply/head-name",
            "BISECT_START",
        ]
        .iter()
        .all(|marker| detached_marker_clear(&repo.join(marker), branch_ref))
}

#[cfg(unix)]
fn detached_marker_clear(marker: &Path, branch_ref: &str) -> bool {
    use rustix::fs::{Mode, OFlags, open};
    use rustix::io::Errno;
    use std::io::Read;

    let marker = match open(
        marker,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(marker) => std::fs::File::from(marker),
        Err(Errno::NOENT) => return true,
        Err(_) => return false,
    };
    let mut name = String::new();
    if !marker.metadata().is_ok_and(|meta| meta.is_file())
        || marker.take(4096).read_to_string(&mut name).is_err()
        || name.len() >= 4096
    {
        return false;
    }
    let name = name.trim_end_matches('\n');
    name != branch_ref && name != branch_ref.strip_prefix("refs/heads/").unwrap_or(branch_ref)
}

#[cfg(not(unix))]
fn detached_marker_clear(_marker: &Path, _branch_ref: &str) -> bool {
    false
}

#[cfg(unix)]
pub(super) fn recorded_branch_absent(request: &LocalWorkspaceRemove, deadline: Instant) -> bool {
    let Some(branch) = request
        .branch_name
        .as_deref()
        .filter(|name| !name.is_empty())
    else {
        return false;
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    matches!(
        runtime.block_on(async {
            tokio::time::timeout_at(deadline.into(), async {
                let source =
                    gobby_core::git_checkout::Checkout::open_for_expiry(&request.source_root)
                        .await?;
                source.local_branch_absent(branch).await
            })
            .await
        }),
        Ok(Ok(true))
    )
}

#[cfg(not(unix))]
pub(super) fn recorded_branch_absent(_request: &LocalWorkspaceRemove, _deadline: Instant) -> bool {
    false
}

#[cfg(unix)]
pub(super) fn merge_proof(
    request: &LocalWorkspaceRemove,
    deadline: Instant,
) -> Result<MergeProof, MergeRefusal> {
    use gobby_agents::effects::WorkspaceMode;
    use gobby_core::git_checkout::{Checkout, Unavailable};

    if request.mode == WorkspaceMode::Clone
        && !request
            .path
            .join(".git")
            .symlink_metadata()
            .is_ok_and(|entry| entry.is_dir() && !entry.is_symlink())
    {
        return Err(MergeRefusal::Unproven);
    }
    let worktree = request.mode == WorkspaceMode::Worktree;
    let landing_unavailable = || {
        if worktree {
            MergeRefusal::LandingUnavailable
        } else {
            MergeRefusal::Unproven
        }
    };
    let runtime = tokio::runtime::Handle::try_current().map_err(|_| MergeRefusal::Unproven)?;
    runtime.block_on(async {
        tokio::time::timeout_at(deadline.into(), async {
            let source = Checkout::open_for_expiry(&request.source_root).await?;
            let checkout = Checkout::open_for_expiry(&request.path).await?;
            // The current branch is empty when the clone's HEAD is detached.
            if !worktree
                && request
                    .branch_name
                    .as_deref()
                    .is_none_or(|branch| branch.is_empty() || branch != checkout.current_branch())
            {
                return Err(MergeRefusal::Unproven);
            }
            let target = if worktree {
                request.merged_into.as_deref()
            } else {
                request.base_branch.as_deref()
            }
            .ok_or_else(landing_unavailable)?;
            let target_oid = source
                .local_branch_commit(target)
                .await
                .map_err(|_| landing_unavailable())?;
            if checkout.has_unsaved_files().await? {
                return Err(if worktree {
                    MergeRefusal::DirtyWorktree
                } else {
                    MergeRefusal::Unproven
                });
            }
            if !checkout.is_ancestor("HEAD", &target_oid).await? {
                return Err(if worktree {
                    MergeRefusal::BranchNotMerged
                } else {
                    MergeRefusal::Unproven
                });
            }
            if !worktree {
                return if checkout.has_unsaved_clone_refs(&target_oid).await? {
                    Err(MergeRefusal::Unproven)
                } else {
                    Ok(MergeProof(None))
                };
            }
            let branch = request.branch_name.as_deref().ok_or(Unavailable)?;
            let source_ref = format!("refs/heads/{branch}");
            let source_oid = source.local_branch_commit(&source_ref).await?;
            let target_ref = format!(
                "refs/heads/{}",
                target.strip_prefix("refs/heads/").unwrap_or(target)
            );
            if source_ref == target_ref {
                return Err(MergeRefusal::Unproven);
            }
            if !source.is_ancestor(&source_oid, &target_oid).await? {
                return Err(MergeRefusal::BranchNotMerged);
            }
            Ok(MergeProof(Some(BranchProof {
                source_ref,
                source_oid,
                target_ref,
                target_oid,
            })))
        })
        .await
        .unwrap_or(Err(MergeRefusal::Unproven))
    })
}

#[cfg(unix)]
pub(super) fn cwd_unoccupied(path: &Path, deadline: Instant) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let output = runtime.block_on(async {
        tokio::time::timeout_at(
            deadline.into(),
            tokio::process::Command::new("lsof")
                .args(["-nP", "-d", "cwd", "-F0n"])
                .kill_on_drop(true)
                .output(),
        )
        .await
    });
    let Ok(Ok(output)) = output else { return false };
    if !output.status.success() || !output.stderr.is_empty() {
        return false;
    }
    let mut observed = false;
    for field in output.stdout.split(|byte| *byte == 0) {
        let Some(name) = field.strip_prefix(b"n") else {
            continue;
        };
        let cwd = Path::new(std::ffi::OsStr::from_bytes(name));
        if !cwd.is_absolute() || cwd.starts_with(path) {
            return false;
        }
        observed = true;
    }
    observed
}

#[cfg(not(unix))]
pub(super) fn cwd_unoccupied(_path: &Path, _deadline: Instant) -> bool {
    false
}

#[cfg(not(unix))]
pub(super) fn merge_proof(
    _request: &LocalWorkspaceRemove,
    _deadline: Instant,
) -> Result<MergeProof, MergeRefusal> {
    Err(MergeRefusal::Unproven)
}

#[cfg(all(test, unix))]
#[path = "expiry_safety/tests.rs"]
mod tests;
