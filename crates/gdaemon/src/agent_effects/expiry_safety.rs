//! Unattended removal uses the admitted Git view with repository configuration excluded.

use gobby_agents::effects::LocalWorkspaceRemove;
use std::time::Instant;

#[cfg(unix)]
pub(super) fn all_work_merged(request: &LocalWorkspaceRemove, deadline: Instant) -> bool {
    use gobby_agents::effects::WorkspaceMode;
    use gobby_core::git_checkout::{Checkout, Unavailable};

    if request.mode == WorkspaceMode::Clone
        && !request
            .path
            .join(".git")
            .symlink_metadata()
            .is_ok_and(|entry| entry.is_dir() && !entry.is_symlink())
    {
        return false;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    runtime
        .block_on(async {
            tokio::time::timeout_at(deadline.into(), async {
                let source = Checkout::open_for_expiry(&request.source_root).await?;
                let checkout = Checkout::open_for_expiry(&request.path).await?;
                let target = if request.mode == WorkspaceMode::Worktree {
                    request.merged_into.as_deref()
                } else {
                    request.base_branch.as_deref()
                };
                let base = source
                    .local_branch_commit(target.ok_or(Unavailable)?)
                    .await?;
                if checkout.has_unsaved_files().await?
                    || !checkout.is_ancestor("HEAD", &base).await?
                {
                    return Ok(false);
                }
                if request.mode == WorkspaceMode::Clone {
                    return Ok(!checkout.has_unsaved_clone_refs(&base).await?);
                }
                let branch = request.branch_name.as_deref().ok_or(Unavailable)?;
                let branch = source
                    .local_branch_commit(&format!("refs/heads/{branch}"))
                    .await?;
                source.is_ancestor(&branch, &base).await
            })
            .await
            .unwrap_or(Err(Unavailable))
        })
        .unwrap_or(false)
}

#[cfg(unix)]
pub(super) fn cwd_unoccupied(path: &std::path::Path, deadline: Instant) -> bool {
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
        let cwd = std::path::Path::new(std::ffi::OsStr::from_bytes(name));
        if !cwd.is_absolute() || cwd.starts_with(path) {
            return false;
        }
        observed = true;
    }
    observed
}

#[cfg(not(unix))]
pub(super) fn cwd_unoccupied(_path: &std::path::Path, _deadline: Instant) -> bool {
    false
}

#[cfg(not(unix))]
pub(super) fn all_work_merged(_request: &LocalWorkspaceRemove, _deadline: Instant) -> bool {
    false
}
