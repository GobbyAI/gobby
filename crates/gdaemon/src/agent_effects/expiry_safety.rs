//! Git proofs for unattended removal, performed while the checkout lock is held.

use std::{path::Path, time::Duration};

use gobby_agents::effects::{LocalWorkspaceRemove, WorkspaceMode};
use gobby_core::git_child::{GitExit, run_git};

pub(super) fn all_work_merged(request: &LocalWorkspaceRemove) -> bool {
    let root = &request.path;
    if request.mode == WorkspaceMode::Clone
        && !root
            .join(".git")
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.is_symlink())
    {
        return false;
    }
    let Some(base_branch) = request.base_branch.as_deref() else {
        return false;
    };
    let base_ref = if base_branch.starts_with("refs/heads/") {
        base_branch.to_owned()
    } else {
        format!("refs/heads/{base_branch}")
    };
    let reference = format!("{base_ref}^{{commit}}");
    let Some(base) = git(&request.source_root, &["rev-parse", "--verify", &reference]) else {
        return false;
    };
    let base = base.trim();
    let top = git(root, &["rev-parse", "--show-toplevel"]);
    if top.as_deref().map(str::trim).map(Path::new) != Some(root.as_path())
        || !git(
            root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        )
        .is_some_and(|status| status.is_empty())
        || git(root, &["merge-base", "--is-ancestor", "HEAD", base]).is_none()
    {
        return false;
    }
    // Clones own their refs. A clean and merged current branch does not cover them.
    if request.mode != WorkspaceMode::Clone {
        return true;
    }
    git(
        root,
        &["for-each-ref", "--format=%(objectname)", "refs/stash"],
    )
    .is_some_and(|stashes| stashes.is_empty())
        && git(
            root,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                &format!("--no-merged={base}"),
                "refs/heads",
                "refs/tags",
            ],
        )
        .is_some_and(|refs| refs.is_empty())
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let args = ["--no-optional-locks", "-c", "core.fsmonitor=false"]
        .into_iter()
        .chain(args.iter().copied())
        .map(Into::into)
        .collect::<Vec<_>>();
    let output = run_git(root, &args, None, Duration::from_secs(10)).ok()?;
    if output.status != GitExit::Code(0) {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}
