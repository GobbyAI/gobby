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
                let base = source
                    .local_branch_commit(request.base_branch.as_deref().ok_or(Unavailable)?)
                    .await?;
                if checkout.has_unsaved_files().await?
                    || !checkout.is_ancestor("HEAD", &base).await?
                {
                    return Ok(false);
                }
                if request.mode == WorkspaceMode::Clone {
                    return Ok(!checkout.has_unsaved_clone_refs(&base).await?);
                }
                Ok::<_, Unavailable>(true)
            })
            .await
            .unwrap_or(Err(Unavailable))
        })
        .unwrap_or(false)
}

#[cfg(not(unix))]
pub(super) fn all_work_merged(_request: &LocalWorkspaceRemove, _deadline: Instant) -> bool {
    false
}
