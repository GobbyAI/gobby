//! Read-only Git inspection before checkout adoption.

use gobby_agents::effects::{InspectedCheckout, LocalCheckoutInspection, WorkspaceMode};
use gobby_core::{
    deployment::{resolve_links, resolve_user_path},
    git_child::{GitExit, run_git},
};
use std::{ffi::OsString, fs, path::Path, time::Duration};

pub(super) fn inspect(
    home: &Path,
    request: &LocalCheckoutInspection,
) -> Result<InspectedCheckout, String> {
    match request.mode {
        WorkspaceMode::Worktree => inspect_worktree(request),
        WorkspaceMode::Clone => inspect_clone(home, request, false),
    }
}

pub(super) fn inspect_for_reconciliation(
    home: &Path,
    request: &LocalCheckoutInspection,
) -> Result<InspectedCheckout, String> {
    match request.mode {
        WorkspaceMode::Worktree => inspect_worktree(request),
        WorkspaceMode::Clone => inspect_clone(home, request, true),
    }
}

fn git_text(root: &Path, args: &[&str], seconds: u64) -> Option<String> {
    let args: Vec<OsString> = args.iter().map(|arg| OsString::from(*arg)).collect();
    let output = run_git(root, &args, None, Duration::from_secs(seconds)).ok()?;
    (output.status == GitExit::Code(0))
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

fn default_branch(root: &Path) -> String {
    if let Some(branch) = git_text(root, &["symbolic-ref", "refs/remotes/origin/HEAD"], 5)
        .as_deref()
        .and_then(|reference| reference.trim().strip_prefix("refs/remotes/origin/"))
        .filter(|branch| !branch.is_empty())
    {
        return branch.to_owned();
    }
    for branch in ["main", "master", "develop"] {
        for prefix in ["refs/heads/", "refs/remotes/origin/"] {
            if git_text(
                root,
                &["rev-parse", "--verify", &format!("{prefix}{branch}")],
                5,
            )
            .is_some()
            {
                return branch.into();
            }
        }
    }
    "main".into()
}

fn inspect_worktree(request: &LocalCheckoutInspection) -> Result<InspectedCheckout, String> {
    let missing = || format!("Worktree path does not exist: {}", request.path.display());
    // Keep the caller's spelling on case-insensitive volumes, as Python resolve does.
    let path = resolve_links(&resolve_user_path(&request.path)).map_err(|_| missing())?;
    let metadata = fs::metadata(&path).map_err(|_| missing())?;
    if !metadata.is_dir() {
        return Err(format!(
            "Worktree path is not a directory: {}",
            path.display()
        ));
    }
    let registrations = git_text(
        &request.source_root,
        &["worktree", "list", "--porcelain", "-z"],
        10,
    )
    .filter(|text| !text.is_empty())
    .ok_or_else(|| {
        format!(
            "Unable to inspect linked worktrees for {}",
            request.source_root.display()
        )
    })?;
    for (index, entry) in registrations.split("\0\0").enumerate() {
        let mut fields = entry.split('\0');
        let Some(registered) = fields
            .next()
            .and_then(|field| field.strip_prefix("worktree "))
        else {
            continue;
        };
        if resolve_links(&resolve_user_path(Path::new(registered)))
            .ok()
            .as_ref()
            != Some(&path)
        {
            continue;
        }
        if index == 0 {
            return Err(format!(
                "Primary checkout cannot be adopted: {}",
                path.display()
            ));
        }
        let mut branch_name = None;
        for field in fields {
            if field == "bare" {
                return Err(format!(
                    "Bare worktree cannot be adopted: {}",
                    path.display()
                ));
            }
            if field == "prunable" || field.starts_with("prunable ") {
                return Err(format!(
                    "Prunable worktree cannot be adopted: {}",
                    path.display()
                ));
            }
            if let Some(branch) = field.strip_prefix("branch refs/heads/") {
                branch_name = Some(branch.to_owned());
            }
        }
        return Ok(InspectedCheckout {
            path,
            branch_name,
            base_branch: default_branch(&request.source_root),
            remote_url: None,
        });
    }
    Err(format!("Path is not a linked worktree: {}", path.display()))
}

fn inspect_clone(
    home: &Path,
    request: &LocalCheckoutInspection,
    unattended: bool,
) -> Result<InspectedCheckout, String> {
    let root = home.join("clones");
    let outside = || format!("Clone path must be under {}", root.display());
    let root = resolve_links(&root).map_err(|_| outside())?;
    let path = resolve_links(&resolve_user_path(&request.path)).map_err(|_| outside())?;
    if path == root || !path.starts_with(&root) {
        return Err(outside());
    }
    let directory = root.join(&request.project_name);
    let project_dir = resolve_links(&directory)
        .map_err(|_| format!("Clone path must be directly under {}", directory.display()))?;
    if path.parent() != Some(project_dir.as_path()) {
        return Err(format!(
            "Clone path must be directly under {}",
            project_dir.display()
        ));
    }
    if !path.is_dir() {
        return Err(format!("Clone path does not exist: {}", path.display()));
    }
    let branch_name = git_text(&path, &["branch", "--show-current"], 5)
        .map(|value| value.trim().to_owned())
        .filter(|branch| !branch.is_empty());
    let commit = git_text(&path, &["rev-parse", "--short", "HEAD"], 5)
        .is_some_and(|value| !value.trim().is_empty());
    let status_available = if unattended {
        admitted_status_available(&path)
    } else {
        // The inspector must not write the index or invoke configured filesystem monitors.
        git_text(
            &path,
            &[
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain",
            ],
            10,
        )
        .is_some()
    };
    if (branch_name.is_none() && !commit) || !status_available {
        return Err(format!("Path is not a valid Git clone: {}", path.display()));
    }
    let remote_url = git_text(&path, &["remote", "get-url", "origin"], 5)
        .map(|value| value.trim().to_owned())
        .filter(|url| !url.is_empty());
    Ok(InspectedCheckout {
        path,
        branch_name,
        base_branch: default_branch(&request.source_root),
        remote_url,
    })
}

#[cfg(unix)]
fn admitted_status_available(path: &Path) -> bool {
    use gobby_core::git_checkout::Checkout;

    tokio::runtime::Handle::try_current().is_ok_and(|runtime| {
        runtime.block_on(async {
            let Ok(checkout) = Checkout::open_for_expiry(path).await else {
                return false;
            };
            checkout.has_uncommitted().await.is_ok()
        })
    })
}

#[cfg(not(unix))]
fn admitted_status_available(_path: &Path) -> bool {
    false
}

#[cfg(test)]
#[path = "adoption/tests.rs"]
mod tests;
