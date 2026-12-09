//! Link and unlink admission: who may change a task's linked commits, from which checkout.
//!
//! Ports the admission half of `link_commit` and `unlink_commit`
//! (`mcp_proxy/tools/task_commits.py:137-282`). The verified caller's provenance holds before
//! Python's order: the task reference, the task's checkout, unlink's session requirement
//! (before any claim check), then claim authority under the tool's own name. SHA
//! normalization, path ownership and persistence belong to the service, which rechecks the
//! claim under the task row lock.

use std::path::{Path, PathBuf};

use gobby_core::daemon_git::DaemonGit;
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::Transaction;
use tokio_postgres::Client;

use super::{
    ClaimActor, REPO_PATH, SESSION_REQUIRED, Verified, caller_claim, named_task, refused,
    session_provenance, verified,
};
use crate::commits::CommitError;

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
    let _ = (tx, task, current_machine, commit_sha, candidate, git);
    Err(refused(
        "PENDING",
        "Commit link admission is not implemented.",
    ))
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
    let _ = (tx, task, current_machine, commit_sha, reason, git);
    Err(refused(
        "PENDING",
        "Commit unlink admission is not implemented.",
    ))
}

#[cfg(test)]
#[path = "task_commit/tests.rs"]
mod tests;
