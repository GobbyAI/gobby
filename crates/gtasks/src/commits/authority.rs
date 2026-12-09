//! Who may link a commit to a task, from which checkout, with which paths.
//!
//! Ports `require_claim_authority` (`mcp_proxy/tools/tasks/_authorization.py:87-136`), the
//! path ownership checks (`tasks/commit_ownership.py`,
//! `workflows/task_claim_state.py::assert_task_edit_paths_available`) and the auto-link lanes
//! of tasks-family Q13b. Python's auto-link tool checks no lane (D10); that defect is not
//! ported: a task filter needs claim authority over the task, and a project-wide scan is
//! the daemon's session-end lane only until a verified coordinator capability exists.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value};
use tokio_postgres::Client;

use super::{AutoLinkRequest, CommitError};

/// `TaskToolErrorCode.SESSION_REQUIRED`.
pub(crate) const SESSION_REQUIRED: &str = "SESSION_REQUIRED";
/// `TaskToolErrorCode.TASK_CLAIM_CONFLICT`.
pub(crate) const TASK_CLAIM_CONFLICT: &str = "TASK_CLAIM_CONFLICT";
/// The call carries no verified caller.
pub(crate) const CALLER_REQUIRED: &str = "CALLER_REQUIRED";
/// A project-wide scan without the coordinator lane.
pub(crate) const COORDINATOR_LANE: &str = "COORDINATOR_LANE";
/// The request names a session, project or task outside the verified scope.
pub(crate) const SCOPE_MISMATCH: &str = "SCOPE_MISMATCH";
/// Python's `Invalid task_id: ...`.
pub(crate) const INVALID_TASK: &str = "INVALID_TASK";
/// `RepoPathValidationError`, `CheckoutNotFoundError` and a missing session machine.
pub(crate) const REPO_PATH: &str = "REPO_PATH";
/// `MachineOwnershipMismatchError`.
pub(crate) const MACHINE_MISMATCH: &str = "MACHINE_MISMATCH";
/// A commit path live-attributed to another claimed task, or unprovable ownership.
pub(crate) const COMMIT_PATHS: &str = "COMMIT_PATHS";

/// `SANCTIONED_PATH` (`mcp_proxy/tools/tasks/_authorization.py:25-27`).
pub(crate) const SANCTIONED_PATH: &str =
    "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.";

/// Who asks for an auto-link.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Actor<'a> {
    /// The daemon's session-end job: the request's session is the ended session, whose
    /// immutable event supplied the project, machine and checkout.
    HookSessionEnd,
    /// A dispatched tool call with the gateway's verified caller.
    External(&'a ToolContext),
}

/// Whose claim authority each per-task link revalidates in its transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaimActor {
    /// The session-end lane: no claim check, path ownership still applies.
    DaemonLane,
    /// A sessionless call the front door verified with an operator key or an unconfined
    /// browser cookie (tasks-family Q13b): claim authority over every task in its project.
    Operator,
    /// A verified caller, with its session when it has one.
    Caller(Option<String>),
}

/// A task filter resolved in the request's project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthorizedTask {
    pub(crate) id: String,
    /// `#N`, else the caller's reference: the key of `linked_tasks`.
    pub(crate) display_ref: String,
    /// The refs a commit message may carry for this task: the caller's, the UUID, `#N`, `N`.
    pub(crate) accepted_refs: BTreeSet<String>,
}

/// An admitted auto-link scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthorizedAutoLink {
    pub(crate) project_id: String,
    pub(crate) project_name: String,
    pub(crate) task: Option<AuthorizedTask>,
    /// The validated checkout every Git call runs in.
    pub(crate) cwd: PathBuf,
    pub(crate) claim_actor: ClaimActor,
}

fn pending() -> CommitError {
    CommitError::Refused {
        code: "PENDING",
        message: "commit authority is not implemented".to_owned(),
        details: None,
    }
}

/// Admit an auto-link before any scan: the actor's lane, the scope and the checkout.
pub(crate) async fn authorize_auto_link(
    _client: &Client,
    _actor: Actor<'_>,
    _request: &AutoLinkRequest<'_>,
) -> Result<AuthorizedAutoLink, CommitError> {
    Err(pending())
}

/// Refuse a mutation of a task claimed by another session, inside the writer's transaction.
pub(crate) async fn require_claim_authority(
    _tx: &Transaction<'_>,
    _task_id: &str,
    _actor: &ClaimActor,
    _action: &str,
) -> Result<(), CommitError> {
    Err(pending())
}

/// `assert_task_edit_paths_available` over the claim owner's session variables: refuse
/// paths live-attributed to another task the owner holds.
pub(crate) fn commit_paths_available(
    _owner_variables: &Map<String, Value>,
    _task_id: &str,
    _paths: &BTreeSet<String>,
    _checkout_root: Option<&str>,
    _commit_path_times: Option<&BTreeMap<String, f64>>,
) -> Result<(), CommitError> {
    Err(pending())
}

/// `assert_auto_link_commit_available`: check one discovered commit before it is linked.
pub(crate) async fn auto_link_commit_available(
    _tx: &Transaction<'_>,
    _task_id: &str,
    _commit_sha: &str,
    _checkout: &Path,
) -> Result<(), CommitError> {
    Err(pending())
}

#[cfg(test)]
#[path = "authority/tests.rs"]
mod tests;
