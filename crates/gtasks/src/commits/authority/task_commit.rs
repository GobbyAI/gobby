//! Link and unlink admission: who may change a task's linked commits, from which checkout.
//!
//! Ports the admission half of `link_commit` and `unlink_commit`
//! (`mcp_proxy/tools/task_commits.py:137-282`). The verified caller's provenance holds before
//! Python's order: the task reference, the task's checkout, unlink's session requirement
//! (before any claim check), then claim authority under the tool's own name.
//!
//! Inside the storage transaction, [`admit_link_commit`] and [`admit_unlink_commit`] then
//! resolve the SHA, check a link's paths against the claim holder's other live edits and
//! read the integration branch, as `link_commit` and `unlink_commit_audited` do.
//! Persistence belongs to the service, which rechecks the claim under the task row lock.
//! Only a single non-merge commit's net diff is ported: a merge commit refuses.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::Transaction;
use tokio_postgres::Client;

use super::{
    COMMIT_PATHS, ClaimActor, GIT_TIMEOUT, REPO_PATH, SESSION_REQUIRED, Verified, caller_claim,
    claim_holder, held_paths_available, named_task, refused, session_provenance, verified,
};
use crate::commits::CommitError;
use crate::git::CHECKOUT_FREE_PROJECT_IDS;

/// `TaskToolErrorCode.SESSION_REQUIRED` text for an unlink without a session.
pub(crate) const UNLINK_SESSION: &str = "Unlinking a commit requires session context.";

/// The task commit tool being admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitAction {
    Link,
    Unlink,
}

impl CommitAction {
    /// The tool name Python's claim refusal carries.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Link => "link_commit",
            Self::Unlink => "unlink_commit",
        }
    }
}

/// One link or unlink call, as dispatched.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TaskCommitRequest<'a> {
    pub(crate) action: CommitAction,
    pub(crate) task_ref: &'a str,
    pub(crate) project_path: Option<&'a Path>,
    /// This daemon's machine.
    pub(crate) current_machine: &'a str,
}

/// An admitted link or unlink: the task, its validated checkout and the caller's standing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthorizedTaskCommit {
    pub(crate) task_id: String,
    /// `#N`, else the task UUID.
    pub(crate) display_ref: String,
    /// The validated checkout every Git call runs in.
    pub(crate) checkout: PathBuf,
    /// Rechecked by the service under the task row lock.
    pub(crate) claim_actor: ClaimActor,
    /// The verified session, `None` for an Operator; unlink's audit actor.
    pub(crate) session: Option<String>,
}

/// Admit a link or unlink call from the dispatcher's verified caller.
pub(crate) async fn authorize_task_commit(
    client: &Client,
    ctx: &ToolContext,
    request: &TaskCommitRequest<'_>,
) -> Result<AuthorizedTaskCommit, CommitError> {
    let tool = request.action.name();
    let current = request.current_machine;
    let project_path = match request.project_path {
        Some(path) => Some(
            path.to_str()
                .ok_or_else(|| refused(REPO_PATH, "project_path is not valid UTF-8"))?,
        ),
        None => None,
    };
    // Provenance holds before any lane, as for auto-link.
    let (session, project, caller_machine) = match verified(ctx, tool)? {
        Verified::Session { session, project } => (
            Some(session),
            project,
            session_provenance(client, ctx, session, project, current, tool).await?,
        ),
        Verified::Operator { project, machine } => (None, project, machine.to_owned()),
    };
    // `_get_task_and_repo_path`: the task, then its checkout.
    let task = named_task(
        client,
        request.task_ref,
        project,
        current,
        &caller_machine,
        project_path,
        "",
    )
    .await?;
    // Unlink needs a session before claim authority, even on an unclaimed task.
    if request.action == CommitAction::Unlink && session.is_none() {
        return Err(refused(SESSION_REQUIRED, UNLINK_SESSION));
    }
    let claim_actor = caller_claim(client, &task, session, tool).await?;
    Ok(AuthorizedTaskCommit {
        task_id: task.id,
        display_ref: task.display_ref,
        checkout: task.checkout,
        claim_actor,
        session: session.map(str::to_owned),
    })
}

/// Refusal code for a SHA that does not name a commit in the task's checkout.
pub(crate) const COMMIT_SHA: &str = "COMMIT_SHA";
/// Refusal code for a commit whose integration-branch status refuses the operation.
pub(crate) const COMMIT_LANDED: &str = "COMMIT_LANDED";
/// Refusal code for an unlink without a reason.
pub(crate) const UNLINK_REASON: &str = "UNLINK_REASON";

/// A link the reviewed policy admits: the canonical short SHA and the candidate decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmittedLink {
    pub(crate) sha: String,
    /// The caller asked for a candidate and the commit is not on the integration branch.
    pub(crate) declared_candidate: bool,
}

/// An unlink the reviewed policy admits: the canonical short SHA and the trimmed reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmittedUnlink {
    pub(crate) sha: String,
    pub(crate) reason: String,
}

/// Admit linking `commit_sha` to an admitted task, inside the storage transaction.
pub(crate) async fn admit_link_commit(
    tx: &Transaction<'_>,
    task: &AuthorizedTaskCommit,
    current_machine: &str,
    commit_sha: &str,
    candidate: bool,
    git: &DaemonGit,
) -> Result<AdmittedLink, CommitError> {
    let root = checkout_root(task);
    let sha = normalize_commit_sha(git, &root, commit_sha).await?;
    let paths = net_commit_paths(git, &root, &sha).await?;
    if let Some(owner) = claim_holder(tx, &task.task_id).await? {
        held_paths_available(tx, &owner, &task.task_id, &sha, &root, &paths, git).await?;
    }
    // `landed_on_integration`: landed history is never a new candidate; unproven refuses.
    let declared_candidate = candidate
        && match on_integration(tx, &task.task_id, current_machine, &sha, git).await? {
            Ok(landed) => !landed,
            Err(_) => {
                return Err(refused(
                    COMMIT_LANDED,
                    format!(
                        "Cannot determine whether {sha} is on the integration branch; refusing \
                         to declare it a candidate."
                    ),
                ));
            }
        };
    Ok(AdmittedLink {
        sha,
        declared_candidate,
    })
}

/// Admit unlinking `commit_sha` from an admitted task, inside the storage transaction.
pub(crate) async fn admit_unlink_commit(
    tx: &Transaction<'_>,
    task: &AuthorizedTaskCommit,
    current_machine: &str,
    commit_sha: &str,
    reason: &str,
    git: &DaemonGit,
) -> Result<AdmittedUnlink, CommitError> {
    let root = checkout_root(task);
    let sha = normalize_commit_sha(git, &root, commit_sha).await?;
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(refused(
            UNLINK_REASON,
            "A reason is required to unlink a commit.",
        ));
    }
    // `integration_refusal`: a landed or unproven commit stays linked.
    match on_integration(tx, &task.task_id, current_machine, &sha, git).await? {
        Ok(false) => Ok(AdmittedUnlink {
            sha,
            reason: reason.to_owned(),
        }),
        Ok(true) => Err(refused(
            COMMIT_LANDED,
            format!("{sha} is on the integration branch; landed commits cannot be unlinked."),
        )),
        Err(why) => Err(refused(COMMIT_LANDED, why)),
    }
}

/// Git's empty tree: a root commit's net change is against it.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// `collect_net_commit_paths_async`'s refusal when the commit cannot be netted.
const NET_DIFF: &str = "Cannot compute the net diff of the linked commits against their base.";
const COMMON_DIR: [&str; 3] = ["rev-parse", "--path-format=absolute", "--git-common-dir"];

fn checkout_root(task: &AuthorizedTaskCommit) -> PathBuf {
    std::fs::canonicalize(&task.checkout).unwrap_or_else(|_| task.checkout.clone())
}

/// Stdout of a zero exit; otherwise Git's exit code, when it exited, and its diagnostic.
async fn git_run(
    git: &DaemonGit,
    cwd: &Path,
    args: &[&str],
) -> Result<String, (Option<i32>, String)> {
    match git
        .run(GitRequest::new(cwd, args.iter().copied(), GIT_TIMEOUT))
        .await
    {
        GitOutcome::Exited {
            code: 0, stdout, ..
        } => String::from_utf8(stdout).map_err(|_| (None, "output is not UTF-8".to_owned())),
        GitOutcome::Exited { code, stderr, .. } => {
            Err((Some(code), String::from_utf8_lossy(&stderr).into_owned()))
        }
        GitOutcome::SpawnFailed(failure) => Err((None, failure.to_string())),
        GitOutcome::TimedOut { stderr, .. } => Err((None, stderr)),
    }
}

/// `normalize_commit_sha`: a commit object, named by Git's canonical unique short SHA.
async fn normalize_commit_sha(
    git: &DaemonGit,
    root: &Path,
    given: &str,
) -> Result<String, CommitError> {
    let invalid = || {
        refused(
            COMMIT_SHA,
            format!("Invalid or unresolved commit SHA: {given}"),
        )
    };
    // A Git argument, never an option.
    if given.chars().count() < 4 || given.starts_with('-') {
        return Err(invalid());
    }
    match git_run(git, root, &["cat-file", "-t", given]).await {
        Ok(kind) if kind.trim() == "commit" => {}
        _ => return Err(invalid()),
    }
    match git_run(git, root, &["rev-parse", "--short", given]).await {
        Ok(short) if !short.trim().is_empty() => Ok(short.trim().to_owned()),
        _ => Err(invalid()),
    }
}

/// `collect_net_commit_paths_async` for one commit: every path its diff against its parent
/// (or the empty tree) changes, a rename's source included. A merge commit's net diff is
/// not ported, so it refuses.
async fn net_commit_paths(
    git: &DaemonGit,
    root: &Path,
    sha: &str,
) -> Result<BTreeSet<String>, CommitError> {
    let net_diff = || refused(COMMIT_PATHS, NET_DIFF);
    let parents = git_run(git, root, &["rev-list", "--parents", "-n", "1", sha])
        .await
        .map_err(|_| net_diff())?;
    let base = match parents.split_whitespace().count() {
        1 => EMPTY_TREE.to_owned(),
        2 => format!("{sha}^1"),
        _ => return Err(net_diff()),
    };
    let listing = git_run(
        git,
        root,
        &[
            "diff",
            "--find-renames",
            "--find-copies",
            "--name-status",
            "-z",
            &base,
            sha,
        ],
    )
    .await
    .map_err(|_| net_diff())?;
    let mut changed = BTreeSet::new();
    let mut fields = listing.split('\0');
    while let Some(status) = fields.next() {
        let Some(kind) = status.trim().chars().next() else {
            continue;
        };
        // Renames and copies name a source then a destination; a copy's source is unchanged.
        let mut names = vec![fields.next().unwrap_or("")];
        if matches!(kind, 'R' | 'C') {
            names.push(fields.next().unwrap_or(""));
        }
        if kind == 'C' {
            names.remove(0);
        }
        changed.extend(names.into_iter().filter_map(repo_path));
    }
    Ok(changed)
}

/// `_normalize_git_repo_path`: a repo-relative path, never absolute or escaping.
fn repo_path(value: &str) -> Option<String> {
    if value.is_empty() || value.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = value
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.contains(&"..") {
        return None;
    }
    Some(parts.join("/"))
}

/// Whether `sha` is on the integration branch of this machine's registered main checkout, or
/// why that is unproven (`landed_on_integration`, `integration_refusal`). With no registered
/// main checkout nothing has landed.
async fn on_integration(
    tx: &Transaction<'_>,
    task_id: &str,
    machine: &str,
    sha: &str,
    git: &DaemonGit,
) -> Result<Result<bool, String>, CommitError> {
    let project: String = tx
        .query_one(
            "SELECT project_id::text FROM tasks WHERE id::text = $1",
            &[&task_id],
        )
        .await?
        .try_get(0)?;
    // `project_checkout_root`: a sentinel project or no checkout row is a `ValueError`.
    if CHECKOUT_FREE_PROJECT_IDS.contains(&project.as_str()) {
        return Ok(Ok(false));
    }
    let Some(row) = tx
        .query_opt(
            "SELECT root_path FROM project_checkouts
             WHERE machine_id::text = $1 AND project_id::text = $2",
            &[&machine, &project],
        )
        .await?
    else {
        return Ok(Ok(false));
    };
    let registered: String = row.try_get(0)?;
    // `main_checkout_target`: the checkout that owns the common Git directory.
    let undetermined =
        |detail: String| format!("Cannot determine the integration branch: {detail}");
    let common = match git_run(git, Path::new(&registered), &COMMON_DIR).await {
        Ok(common) => PathBuf::from(common.trim()),
        Err((_, stderr)) => {
            return Ok(Err(undetermined(format!(
                "git {}: {stderr}",
                COMMON_DIR.join(" ")
            ))));
        }
    };
    let main = common
        .parent()
        .map_or_else(|| common.clone(), Path::to_path_buf);
    let branch = match git_run(git, &main, &["symbolic-ref", "--quiet", "HEAD"]).await {
        Ok(head) => head.trim().strip_prefix("refs/heads/").map(str::to_owned),
        Err((Some(1), _)) => None,
        Err((_, stderr)) => {
            return Ok(Err(undetermined(format!(
                "could not read main checkout branch: {stderr}"
            ))));
        }
    };
    let Some(branch) = branch else {
        return Ok(Err(undetermined(
            "the main checkout is not on a branch.".to_owned(),
        )));
    };
    let integration = format!("refs/heads/{branch}");
    Ok(
        match git_run(
            git,
            &main,
            &["merge-base", "--is-ancestor", sha, &integration],
        )
        .await
        {
            Ok(_) => Ok(true),
            Err((Some(1), _)) => Ok(false),
            Err(_) => Err(format!(
                "Cannot determine whether {sha} is on the integration branch."
            )),
        },
    )
}

#[cfg(test)]
#[path = "task_commit/tests.rs"]
mod tests;
