//! Staged commit ownership. The lifecycle binds this fact only when all ownership reads are served.

use gobby_core::git_child::GitExit;
use serde_json::{Map, Value};

use super::FactReads;
use super::ownership_evidence::{
    Inspection, Paths, TIMEOUT, covers, current_owned_paths, dirty_paths, git_failure, git_paths,
    operation_exemptions, operation_paths, overlaps, unavailable,
};
use super::reads::{CleanLedgerRelease, ForeignPathOwner, OwnershipReadError, PathOwners};
use crate::normalize::git_commit::{
    GitCommitInvocation, parse_git_commit_invocations, resolve_commit_inspect_cwd,
};
use crate::normalize::paths::{join, normpath};
use crate::normalize::pyre::py_strip;
use crate::seams::PathKind;

const STAGED_DIFF: &[&str] = &[
    "diff",
    "--cached",
    "--name-only",
    "-z",
    "--diff-filter=ACDMRTUXB",
];
const HEAD_DIFF: &[&str] = &[
    "diff",
    "HEAD",
    "--name-only",
    "-z",
    "--diff-filter=ACDMRTUXB",
];

pub(super) struct StagedCommitInput<'a> {
    pub(super) shell_tool: bool,
    pub(super) undecodable_input: bool,
    pub(super) command: &'a str,
    /// Effective tool cwd, resolved by the admitted event host before either ownership fact runs.
    pub(super) cwd: Option<&'a str>,
    pub(super) project_path: &'a str,
    pub(super) session_id: &'a str,
    pub(super) variables: Option<&'a Map<String, Value>>,
}

#[derive(Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct StagedCommitConflict {
    pub(super) reason: String,
    pub(super) releases: Vec<CleanLedgerRelease>,
}

struct CheckoutInspection {
    root: String,
    owners: PathOwners,
    staged: Option<Paths>,
    candidates: Option<Paths>,
}

pub(super) async fn foreign_staged_commit_conflict(
    reads: &dyn FactReads,
    input: StagedCommitInput<'_>,
) -> StagedCommitConflict {
    let mut result = StagedCommitConflict::default();
    if !input.shell_tool {
        return result;
    }
    if input.undecodable_input {
        result.reason = "Shell tool input arrived as undecodable JSON, so Gobby can't check it for a git commit that would record another session's staged files. Retry the command.".into();
        return result;
    }
    let commits = parse_git_commit_invocations(input.command);
    if commits.is_empty() {
        return result;
    }
    if commits.iter().any(|invocation| invocation.cwd_unverified) {
        result.reason = "Commit blocked: Gobby cannot prove this command's working directory or affected paths. Use valid shell syntax, a literal workdir and literal paths without patterns so checkout ownership can be verified.".into();
        return result;
    }
    result.reason = match inspect_staged_commits(reads, &input, &commits, &mut result.releases)
        .await
    {
        Ok(reason) => reason,
        Err(error) => format!(
            "Commit blocked: Gobby could not verify staged-path ownership ({error}). Fix that cause, or retry once the daemon and repository are available."
        ),
    };
    result
}

async fn inspect_staged_commits(
    reads: &dyn FactReads,
    input: &StagedCommitInput<'_>,
    commits: &[GitCommitInvocation],
    releases: &mut Vec<CleanLedgerRelease>,
) -> Inspection<String> {
    let command_cwd = normpath(
        input
            .cwd
            .filter(|cwd| !cwd.is_empty())
            .unwrap_or(input.project_path),
    );
    let mut checkouts: Vec<CheckoutInspection> = Vec::new();
    let mut command_cwd_is_dir = None;
    for invocation in commits {
        let target = invocation
            .chdir
            .as_deref()
            .map(|chdir| (chdir.starts_with('/'), normpath(&join(&command_cwd, chdir))));
        if let Some((true, target)) = &target
            && target != &command_cwd
            && !is_dir(reads, target).await?
        {
            return Ok(missing_directory(target));
        }
        let cwd_exists = match command_cwd_is_dir {
            Some(exists) => exists,
            None => {
                let exists = is_dir(reads, &command_cwd).await?;
                command_cwd_is_dir = Some(exists);
                exists
            }
        };
        if let Some((absolute, target)) = &target {
            if !cwd_exists && (!absolute || target == &command_cwd) {
                return Ok(missing_directory(&command_cwd));
            }
            if !absolute && target != &command_cwd && !is_dir(reads, target).await? {
                return Ok(missing_directory(target));
            }
        }
        let git_cwd = if cwd_exists {
            &command_cwd
        } else {
            input.project_path
        };
        let Some(root) = resolve_checkout(reads, git_cwd, &invocation.root_options).await? else {
            continue;
        };
        let checkout_index = match checkouts.iter().position(|checkout| checkout.root == root) {
            Some(index) => index,
            None => {
                let owners = reads
                    .live_path_owners(&root, input.session_id, None)
                    .await?;
                checkouts.push(CheckoutInspection {
                    root,
                    owners,
                    staged: None,
                    candidates: None,
                });
                checkouts.len() - 1
            }
        };
        let checkout = &mut checkouts[checkout_index];
        if checkout.owners.is_empty() && overlaps(variables(input)?, &checkout.root).is_empty() {
            continue;
        }
        let inspect_cwd = resolve_commit_inspect_cwd(
            invocation.chdir.as_deref(),
            invocation.work_tree.as_deref(),
            Some(git_cwd),
            input.project_path,
        );
        let mut paths = Paths::new();
        if !invocation.pathspecs.is_empty() {
            let mut args = vec![
                "ls-files",
                "-z",
                "--full-name",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
            ];
            args.extend(invocation.pathspecs.iter().map(String::as_str));
            paths.extend(git_paths(reads, &inspect_cwd, &args).await?);
        }
        if invocation.pathspecs.is_empty() || invocation.include_staged {
            if checkout.staged.is_none() {
                checkout.staged = Some(git_paths(reads, &checkout.root, STAGED_DIFF).await?);
            }
            if let Some(staged) = &checkout.staged {
                paths.extend(staged.iter().cloned());
            }
        }
        if invocation.all_tracked {
            paths.extend(git_paths(reads, &checkout.root, HEAD_DIFF).await?);
        }
        checkout
            .candidates
            .get_or_insert_with(Paths::new)
            .extend(paths);
    }

    let mut conflicts = Vec::new();
    for CheckoutInspection {
        root,
        owners,
        candidates,
        ..
    } in checkouts
    {
        let Some(mut candidates) = candidates else {
            continue;
        };
        let variables = variables(input)?;
        let operation = operation_paths(reads, &root).await?;
        let overlaps = overlaps(variables, &root);
        let ambiguous: Vec<_> = candidates
            .intersection(&operation)
            .filter(|path| overlaps.contains(*path))
            .cloned()
            .collect();
        if !ambiguous.is_empty() {
            return Ok(format!(
                "Commit blocked: Git operation paths have ambiguous overlapping writes: {}. Resolve their ownership before committing.",
                ambiguous.join(", ")
            ));
        }
        let (exempt, protected) =
            operation_exemptions(reads, variables, &root, &operation, &owners, overlaps).await?;
        let mut current = current_owned_paths(reads, variables, input.session_id, &root).await?;
        current.retain(|path| !protected.iter().any(|foreign| covers(path, foreign)));
        candidates.retain(|path| {
            !current.iter().any(|owned| covers(owned, path)) && !exempt.contains(path)
        });
        let scoped = scope_owners(&owners, &candidates, &current);
        let queried = scoped.keys().cloned().collect();
        let dirt = dirty_paths(reads, &root, &queried).await?;
        let mut clean_by_owner: Vec<CleanLedgerRelease> = Vec::new();
        for (path, holders) in scoped {
            if dirt.iter().any(|child| covers(&path, child)) {
                for owner in holders {
                    if !conflicts.contains(&owner) {
                        conflicts.push(owner);
                    }
                }
            } else {
                for owner in holders {
                    if let Some(release) = clean_by_owner
                        .iter_mut()
                        .find(|release| release.owner_session_id == owner.owner_session_id)
                    {
                        release.paths.insert(path.clone());
                    } else {
                        clean_by_owner.push(CleanLedgerRelease {
                            owner_session_id: owner.owner_session_id,
                            checkout_root: root.clone(),
                            paths: Paths::from([path.clone()]),
                        });
                    }
                }
            }
        }
        releases.extend(clean_by_owner);
    }
    Ok(format_conflicts(conflicts))
}

fn variables<'a>(input: &StagedCommitInput<'a>) -> Inspection<&'a Map<String, Value>> {
    input.variables.ok_or(OwnershipReadError::Database)
}

fn missing_directory(path: &str) -> String {
    format!(
        "Commit blocked: its working directory {path} does not exist, so Gobby cannot resolve the repository it targets. Run the commit from an existing directory, creating a new repository in an earlier command."
    )
}

async fn is_dir(reads: &dyn FactReads, path: &str) -> Inspection<bool> {
    match reads.path_kinds(None, &[path]).await?.as_slice() {
        [PathKind::Dir] => Ok(true),
        [PathKind::File | PathKind::Other | PathKind::Missing] => Ok(false),
        _ => Err(unavailable(format!("cannot inspect path {path}"))),
    }
}

async fn resolve_checkout(
    reads: &dyn FactReads,
    cwd: &str,
    root_options: &[String],
) -> Inspection<Option<String>> {
    let mut args: Vec<_> = root_options.iter().map(String::as_str).collect();
    args.extend(["-c", "core.fsmonitor=false", "rev-parse", "--show-toplevel"]);
    let output = reads.git(cwd, &args, TIMEOUT).await;
    if let Ok(output) = &output
        && output.status == GitExit::Code(0)
    {
        let root = std::str::from_utf8(&output.stdout)
            .map(py_strip)
            .map_err(|_| unavailable("git rev-parse returned a non-UTF-8 root"))?;
        return if root.is_empty() {
            Err(unavailable("git rev-parse returned no worktree root"))
        } else {
            Ok(Some(normpath(root)))
        };
    }
    let detail = git_failure(&output);
    if detail.to_lowercase().contains("not a git repository") {
        Ok(None)
    } else {
        Err(unavailable(format!(
            "git rev-parse --show-toplevel failed: {detail}"
        )))
    }
}

fn scope_owners(owners: &PathOwners, candidates: &Paths, current: &Paths) -> PathOwners {
    let mut scoped = PathOwners::new();
    for (owned, holders) in owners {
        for path in candidates {
            let scope = if owned != path && covers(owned, path) {
                if current.iter().any(|own| covers(own, path)) {
                    continue;
                }
                path
            } else if covers(path, owned) {
                owned
            } else {
                continue;
            };
            let entries = scoped.entry(scope.clone()).or_default();
            for holder in holders {
                let mut holder = holder.clone();
                holder.path.clone_from(scope);
                if !entries.contains(&holder) {
                    entries.push(holder);
                }
            }
        }
    }
    for holders in scoped.values_mut() {
        holders.sort_by(|a, b| (&a.session_ref, &a.task_ref).cmp(&(&b.session_ref, &b.task_ref)));
    }
    scoped
}

fn format_conflicts(mut conflicts: Vec<ForeignPathOwner>) -> String {
    if conflicts.is_empty() {
        return String::new();
    }
    conflicts.sort_by(|a, b| {
        (&a.path, &a.session_ref, &a.task_ref).cmp(&(&b.path, &b.session_ref, &b.task_ref))
    });
    let mut lines = vec!["Commit blocked: staged path(s) hold another live session's uncommitted work (rule 2: do not commit files you did not create or mutate):".into()];
    lines.extend(conflicts.into_iter().map(|owner| {
        let task = if owner
            .owner_task_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
        {
            format!("task {}", owner.task_ref)
        } else {
            "no claimed task".into()
        };
        format!("- {} — session {}, {task}", owner.path, owner.session_ref)
    }));
    lines.push("Commit only your own paths with `git commit --only -- <paths>`, or ask each owner with `gobby-agents:send_message` to commit first.".into());
    lines.join("\n")
}

#[cfg(test)]
#[path = "foreign_staged_commit_tests.rs"]
mod tests;
