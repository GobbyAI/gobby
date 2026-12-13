use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use gobby_core::git_child::GitExit;
use serde_json::{Map, Value};

use super::commit_scope::{CommitScope, parse_commit_scope, parse_fast_forward};
use super::{FactReads, session_dirty_file_set_for_checkout};
use crate::condition::helpers::message_delivery::is_session_uuid;
use crate::condition::helpers::paths::is_resolved_plan_artifact;
use crate::engine::observers::Read;
use crate::normalize::paths::{join, normpath};
use crate::normalize::pyre::py_strip;

const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const ROOT_TIMEOUT: Duration = Duration::from_secs(5);
const DIFF: &[&str] = &[
    "diff",
    "--name-only",
    "--no-renames",
    "--no-relative",
    "--ignore-submodules=none",
    "-z",
];

pub(super) struct CommitReviewInput<'a> {
    pub(super) command: &'a Value,
    pub(super) cwd: Option<&'a str>,
    pub(super) project_path: &'a str,
    pub(super) project_id: Option<&'a str>,
    pub(super) session_id: Option<&'a str>,
    pub(super) variables: Option<&'a Map<String, Value>>,
    pub(super) integration_branch: Option<&'a str>,
    pub(super) base_merge: bool,
}

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct CommitReviewScope {
    pub(super) has_reviewable_paths: bool,
    pub(super) session_owned_reviewable_paths: Option<Vec<String>>,
    pub(super) records_only_plan_paths: bool,
}

pub(super) async fn inspect_commit_review_scope(
    reads: &dyn FactReads,
    input: CommitReviewInput<'_>,
) -> CommitReviewScope {
    let empty_paths = || input.variables.map(|_| Vec::new());
    if input.base_merge {
        return CommitReviewScope {
            has_reviewable_paths: false,
            session_owned_reviewable_paths: empty_paths(),
            records_only_plan_paths: false,
        };
    }
    let Some(scope) = parse_commit_scope(input.command) else {
        let exempt = match parse_fast_forward(input.command) {
            Some((target, chdir)) => {
                reviewed_fast_forward(reads, &input, &target, chdir.as_deref()).await
            }
            None => false,
        };
        return CommitReviewScope {
            has_reviewable_paths: !exempt,
            session_owned_reviewable_paths: if exempt { empty_paths() } else { None },
            records_only_plan_paths: false,
        };
    };

    let cwd = inspect_cwd(&input, scope.chdir.as_deref());
    let Some(paths) = recorded_paths(reads, &cwd, &scope)
        .await
        .filter(|paths| !paths.is_empty())
    else {
        return CommitReviewScope {
            has_reviewable_paths: true,
            session_owned_reviewable_paths: empty_paths(),
            records_only_plan_paths: false,
        };
    };
    let root = if input.variables.is_some() {
        git_worktree_root(reads, &cwd, input.project_path).await
    } else {
        None
    };
    let plan_grant = match input.session_id.filter(|id| is_session_uuid(id)) {
        Some(id) => matches!(
            reads
                .session_has_capability(id, "commit_plan_artifacts_without_review")
                .await,
            Read::Available(true)
        ),
        None => false,
    };
    let mut reviewable = BTreeSet::new();
    for path in &paths {
        if is_documentation(path) {
            continue;
        }
        if plan_grant && is_plan_artifact(reads, root.as_deref(), path).await {
            continue;
        }
        reviewable.insert(path.as_slice());
    }
    let owned = match (input.variables, root) {
        (Some(variables), Some(root)) => {
            session_dirty_file_set_for_checkout(reads, variables, &root)
                .await
                .map(|paths| {
                    paths
                        .into_iter()
                        .filter(|path| reviewable.contains(path.as_bytes()))
                        .collect()
                })
        }
        _ => None,
    };
    CommitReviewScope {
        has_reviewable_paths: !reviewable.is_empty(),
        session_owned_reviewable_paths: owned,
        records_only_plan_paths: paths.iter().all(|path| path.starts_with(b".gobby/plans/")),
    }
}

fn inspect_cwd(input: &CommitReviewInput<'_>, chdir: Option<&str>) -> String {
    let base = input
        .cwd
        .filter(|cwd| !cwd.is_empty())
        .unwrap_or(input.project_path);
    match chdir.filter(|path| !path.is_empty()) {
        Some(path) => normpath(&join(base, path)),
        None => normpath(base),
    }
}

async fn reviewed_fast_forward(
    reads: &dyn FactReads,
    input: &CommitReviewInput<'_>,
    target_ref: &str,
    chdir: Option<&str>,
) -> bool {
    let cwd = inspect_cwd(input, chdir);
    let registered_branch;
    let branch = if let Some(project) = input.project_id.filter(|id| !id.is_empty()) {
        let Read::Available((path, branch)) = reads.main_checkout_target(project).await else {
            return false;
        };
        if branch.is_empty() || !shares_main_checkout(reads, &cwd, &path).await {
            return false;
        }
        registered_branch = branch;
        registered_branch.as_str()
    } else {
        let Some(branch) = input.integration_branch.filter(|branch| !branch.is_empty()) else {
            return false;
        };
        branch
    };
    if !diff_paths(reads, &cwd, &["--cached", "HEAD"], &[])
        .await
        .is_some_and(|paths| paths.is_empty())
    {
        return false;
    }
    let Some(head) = resolve_commit(reads, &cwd, "HEAD").await else {
        return false;
    };
    let Some(target) = resolve_commit(reads, &cwd, &format!("{target_ref}^{{commit}}")).await
    else {
        return false;
    };
    let Some(integration) =
        resolve_commit(reads, &cwd, &format!("refs/heads/{branch}^{{commit}}")).await
    else {
        return false;
    };
    if git_stdout(
        reads,
        &cwd,
        &["merge-base", "--is-ancestor", &head, &target],
        GIT_TIMEOUT,
    )
    .await
    .is_none()
    {
        return false;
    }
    let args = [
        "rev-list",
        &target,
        &format!("^{head}"),
        &format!("^{integration}"),
        "--",
    ];
    git_stdout(reads, &cwd, &args, GIT_TIMEOUT)
        .await
        .is_some_and(|stdout| std::str::from_utf8(&stdout).is_ok_and(|text| text.trim().is_empty()))
}

async fn shares_main_checkout(reads: &dyn FactReads, cwd: &str, main: &str) -> bool {
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let Some(stdout) = git_stdout(reads, cwd, &args, GIT_TIMEOUT).await else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&stdout) else {
        return false;
    };
    let Some(parent) = Path::new(text.trim()).parent().and_then(Path::to_str) else {
        return false;
    };
    let Read::Available(parent) = reads.checkout_root(parent).await else {
        return false;
    };
    matches!(reads.checkout_root(main).await, Read::Available(main) if parent == main)
}

async fn resolve_commit(reads: &dyn FactReads, cwd: &str, reference: &str) -> Option<String> {
    let args = ["rev-parse", "--verify", "--end-of-options", reference];
    let stdout = git_stdout(reads, cwd, &args, GIT_TIMEOUT).await?;
    let oid = std::str::from_utf8(&stdout).ok()?.trim();
    (matches!(oid.len(), 40 | 64)
        && oid
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
    .then(|| oid.to_owned())
}

async fn recorded_paths(
    reads: &dyn FactReads,
    cwd: &str,
    scope: &CommitScope,
) -> Option<BTreeSet<Vec<u8>>> {
    let staged_pathspecs = if scope.include_staged {
        &[][..]
    } else {
        &scope.pathspecs
    };
    let mut paths = diff_paths(reads, cwd, &["--cached"], staged_pathspecs).await?;
    if scope.all_tracked || !scope.pathspecs.is_empty() {
        paths.extend(diff_paths(reads, cwd, &[], &scope.pathspecs).await?);
        if !scope.added_paths.is_empty() {
            let matching = untracked_paths(reads, cwd, &scope.pathspecs).await;
            let added = untracked_paths(reads, cwd, &scope.added_paths).await;
            paths.extend(matching?.intersection(&added?).cloned());
        }
    }
    Some(paths)
}

async fn diff_paths(
    reads: &dyn FactReads,
    cwd: &str,
    options: &[&str],
    pathspecs: &[String],
) -> Option<BTreeSet<Vec<u8>>> {
    let mut args = DIFF.to_vec();
    args.extend_from_slice(options);
    if !pathspecs.is_empty() {
        args.push("--");
        args.extend(pathspecs.iter().map(String::as_str));
    }
    read_git_paths(reads, cwd, &args).await
}

async fn untracked_paths(
    reads: &dyn FactReads,
    cwd: &str,
    pathspecs: &[String],
) -> Option<BTreeSet<Vec<u8>>> {
    let mut args = vec![
        "ls-files",
        "--others",
        "--exclude-standard",
        "--full-name",
        "-z",
        "--",
    ];
    args.extend(pathspecs.iter().map(String::as_str));
    read_git_paths(reads, cwd, &args).await
}

async fn read_git_paths(
    reads: &dyn FactReads,
    cwd: &str,
    args: &[&str],
) -> Option<BTreeSet<Vec<u8>>> {
    let stdout = git_stdout(reads, cwd, args, GIT_TIMEOUT).await?;
    Some(
        stdout
            .split(|&byte| byte == 0)
            .filter(|path| !path.is_empty())
            .map(<[u8]>::to_vec)
            .collect(),
    )
}

async fn git_worktree_root(
    reads: &dyn FactReads,
    inspect_cwd: &str,
    project_path: &str,
) -> Option<String> {
    for candidate in [inspect_cwd.trim(), project_path.trim()] {
        if candidate.is_empty() {
            continue;
        }
        if let Some(stdout) = git_stdout(
            reads,
            candidate,
            &["rev-parse", "--show-toplevel"],
            ROOT_TIMEOUT,
        )
        .await
        {
            let root = std::str::from_utf8(&stdout).ok()?.trim();
            if !root.is_empty() {
                return Some(root.into());
            }
        }
    }
    None
}

async fn git_stdout(
    reads: &dyn FactReads,
    cwd: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<Vec<u8>> {
    let output = reads.git(cwd, args, timeout).await.ok()?;
    (output.status == GitExit::Code(0)).then_some(output.stdout)
}

fn is_documentation(path: &[u8]) -> bool {
    let Some(name) = path
        .rsplit(|&byte| byte == b'/')
        .find(|part| !part.is_empty() && *part != b".")
    else {
        return false;
    };
    let Some(dot) = name.iter().rposition(|&byte| byte == b'.') else {
        return false;
    };
    dot != 0
        && [b".md".as_slice(), b".mdx", b".txt", b".rst", b".adoc"]
            .iter()
            .any(|suffix| name[dot..].eq_ignore_ascii_case(suffix))
}

async fn is_plan_artifact(reads: &dyn FactReads, root: Option<&str>, path: &[u8]) -> bool {
    let (Some(root), Ok(path)) = (root, std::str::from_utf8(path)) else {
        return false;
    };
    let path = py_strip(path);
    if path.is_empty() || path.starts_with('~') {
        return false;
    }
    let Read::Available(root) = reads.checkout_root(root).await else {
        return false;
    };
    let candidate = Path::new(&root).join(path);
    let Some(raw) = candidate.to_str() else {
        return false;
    };
    matches!(reads.checkout_root(raw).await, Read::Available(candidate) if
        is_resolved_plan_artifact(Path::new(&candidate), Path::new(&root), true))
}

#[cfg(test)]
#[path = "commit_review_tests.rs"]
mod tests;
