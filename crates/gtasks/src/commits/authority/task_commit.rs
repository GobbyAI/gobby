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

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::Transaction;
use tokio_postgres::Client;

use super::{
    AuthorizedAutoLink, AuthorizedTask, COMMIT_PATHS, ClaimActor, ClaimManager, GIT_TIMEOUT,
    NamedTask, REPO_PATH, SESSION_REQUIRED, Verified, caller_claim, claim_holder,
    held_paths_available, named_task, project_name, project_scan, refused, session_provenance,
    verified,
};
use crate::commits::CommitError;
use crate::diff::net_patch::collect_commit_paths;
use crate::git::CHECKOUT_FREE_PROJECT_IDS;

/// `TaskToolErrorCode.SESSION_REQUIRED` text for an unlink without a session.
pub(crate) const UNLINK_SESSION: &str = "Unlinking a commit requires session context.";

pub(super) async fn named_auto_link(
    client: &Client,
    reference: &str,
    project: &str,
    task: NamedTask,
    claim_actor: ClaimActor,
) -> Result<AuthorizedAutoLink, CommitError> {
    let mut accepted_refs: BTreeSet<String> = [reference.to_owned(), task.id.clone()].into();
    if let Some(seq) = task.seq {
        accepted_refs.insert(format!("#{seq}"));
        accepted_refs.insert(seq.to_string());
    }
    Ok(AuthorizedAutoLink {
        // Python resolves `#N` in the task's project, and keeps the tags that carry the
        // caller's project name.
        project_id: task.project,
        project_name: project_name(client, project).await?,
        task: Some(AuthorizedTask {
            id: task.id,
            display_ref: task.display_ref,
            accepted_refs,
        }),
        cwd: task.checkout,
        claim_actor,
    })
}

pub(crate) async fn authorize_operator_auto(
    client: &Client,
    project: &str,
    machine: &str,
    reference: Option<&str>,
    checkout: Option<&str>,
) -> Result<AuthorizedAutoLink, CommitError> {
    let actor = ClaimActor::Operator;
    let Some(reference) = reference else {
        return project_scan(client, project, machine, machine, checkout, actor).await;
    };
    let task = named_task(
        client,
        reference,
        project,
        machine,
        machine,
        checkout,
        "Invalid task_id: ",
    )
    .await?;
    named_auto_link(client, reference, project, task, actor).await
}

pub(crate) async fn authorize_operator_commit(
    client: &Client,
    project: &str,
    machine: &str,
    reference: &str,
    checkout: Option<&str>,
) -> Result<AuthorizedTaskCommit, CommitError> {
    let task = named_task(client, reference, project, machine, machine, checkout, "").await?;
    Ok(AuthorizedTaskCommit {
        task_id: task.id,
        display_ref: task.display_ref,
        checkout: task.checkout,
        claim_actor: ClaimActor::Operator,
        session: None,
    })
}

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
    authorize_task_commit_as(client, ctx, request, None).await
}

/// [`authorize_task_commit`], with the grant that admits the caller over another session's claim.
pub(crate) async fn authorize_task_commit_as(
    client: &Client,
    ctx: &ToolContext,
    request: &TaskCommitRequest<'_>,
    manager: Option<ClaimManager>,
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
            session_provenance(client, ctx, session, project, tool).await?,
        ),
        Verified::Operator { project, machine } | Verified::Anonymous { project, machine } => {
            (None, project, machine.to_owned())
        }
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
    let claim_actor = caller_claim(client, &task, session, manager, tool).await?;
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
    // Every parent's delta: a merge answers for whichever branch it is delivered onto.
    let commit = collect_commit_paths(git, &root, &sha)
        .await
        .map_err(|_| refused(COMMIT_PATHS, NET_DIFF))?;
    if let Some(owner) = claim_holder(tx, &task.task_id).await? {
        held_paths_available(tx, &owner, &task.task_id, &root, &commit).await?;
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

/// The refusal when the commit's paths cannot be read completely.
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
pub(crate) async fn normalize_commit_sha(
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
    // Stored objects only, the same view the path proof reads.
    let exact = "--no-replace-objects";
    match git_run(git, root, &[exact, "cat-file", "-t", given]).await {
        Ok(kind) if kind.trim() == "commit" => {}
        _ => return Err(invalid()),
    }
    match git_run(git, root, &[exact, "rev-parse", "--short", given]).await {
        Ok(short) if !short.trim().is_empty() => Ok(short.trim().to_owned()),
        _ => Err(invalid()),
    }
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
