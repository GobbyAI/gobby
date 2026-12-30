//! Who may link a commit to a task, from which checkout, with which paths.
//!
//! Ports `require_claim_authority` (`mcp_proxy/tools/tasks/_authorization.py:87-136`), the
//! path ownership checks (`tasks/commit_ownership.py`,
//! `workflows/task_claim_state.py::assert_task_edit_paths_available`) and the auto-link lanes
//! of tasks-family Q13b. Python's auto-link tool checks no lane (D10); that defect is not
//! ported: a task filter needs claim authority over the task, and a project-wide scan is
//! the daemon's session-end lane or a verified Operator only, until a verified coordinator
//! capability exists.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gobby_core::daemon_git::DaemonGit;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Map, Value, json};
use tokio_postgres::Client;

use super::{AutoLinkRequest, AutoLinkResult, CommitError};
use crate::detail::resolve_mcp_task_reference;
use crate::diff::net_patch::{CommitPaths, collect_commit_paths};
use crate::git::{
    CheckoutScope, LivePathConflict, ProjectCheckoutScope, RepoPathRefusal,
    resolve_project_repo_path, resolve_task_repo_path,
};
use crate::targets::CheckoutRefusal;

mod claim_manager;
mod edit_provenance;

pub(crate) use claim_manager::ClaimManager;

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

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const AUTO_LINK: &str = "auto_link_commits";
const COORDINATOR_ONLY: &str = "Cannot auto_link_commits: a project-wide scan is coordinator-lane \
                                only, and no verified coordinator capability is available.";
const UNPROVEN_DISCOVERY: &str = "Cannot prove automatically discovered commit path ownership.";

/// Who asks for an auto-link.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Actor<'a> {
    /// The daemon's session-end job: the request's session is the ended session, whose
    /// immutable event supplied the project, machine and checkout.
    HookSessionEnd,
    /// A dispatched tool call with the gateway's verified caller.
    External(&'a ToolContext),
    /// The same call, admitted over another session's claim by its caller's grant.
    Manager(&'a ToolContext, ClaimManager),
}

/// Whose claim authority each per-task link revalidates in its transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaimActor {
    /// The session-end lane: no claim check, path ownership still applies.
    DaemonLane,
    /// A sessionless call the front door verified with an operator key or an unconfined
    /// browser cookie (tasks-family Q13b): claim authority over the task it names, which a
    /// UUID can place in any project.
    Operator,
    /// A verified caller, with its session when it has one.
    Caller(Option<String>),
    /// A verified caller whose `manage_task_claims` grant stands in for the claim.
    Manager(ClaimManager),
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

fn refused(code: &'static str, message: impl Into<String>) -> CommitError {
    CommitError::Refused {
        code,
        message: message.into(),
        details: None,
    }
}

/// `MachineOwnershipMismatchError` for `project`'s checkout, with its whole `to_dict` answer as
/// the details.
fn machine_mismatch(project: &str, owner: &str, current: &str) -> CommitError {
    let refusal = CheckoutRefusal::MachineMismatch {
        project: project.to_owned(),
        owner: owner.to_owned(),
        current: current.to_owned(),
    };
    CommitError::Refused {
        code: MACHINE_MISMATCH,
        message: refusal.to_string(),
        details: Some(refusal.answer()),
    }
}

/// A refused checkout of `project`, asked for from `caller_machine`.
fn path_refusal(
    refusal: RepoPathRefusal,
    project: &str,
    caller_machine: &str,
    current: &str,
) -> CommitError {
    match refusal {
        RepoPathRefusal::MachineMismatch(_) => machine_mismatch(project, caller_machine, current),
        RepoPathRefusal::Path(message) => refused(REPO_PATH, message),
    }
}

/// A session's project and machine, `None` when no such session exists.
async fn session_scope(
    client: &Client,
    session: &str,
) -> Result<Option<(Option<String>, Option<String>)>, CommitError> {
    let row = client
        .query_opt(
            "SELECT project_id::text, machine_id::text FROM sessions WHERE id::text = $1",
            &[&session],
        )
        .await?;
    Ok(match row {
        Some(row) => Some((row.try_get(0)?, row.try_get(1)?)),
        None => None,
    })
}

/// Python's `session_machine_id` refusal.
fn missing_machine(session: &str) -> CommitError {
    refused(
        REPO_PATH,
        format!("session {session} has no machine_id for project checkout"),
    )
}

async fn project_name(client: &Client, project: &str) -> Result<String, CommitError> {
    let row = client
        .query_opt("SELECT name FROM projects WHERE id::text = $1", &[&project])
        .await?;
    match row {
        Some(row) => Ok(row.try_get(0)?),
        None => Err(refused(
            SCOPE_MISMATCH,
            format!("Project {project} not found."),
        )),
    }
}

/// The claim decision of `require_claim_authority`, once owner and delegation are known. A
/// [`ClaimManager`]'s grant counts as a delegation.
fn claim_decision(
    action: &str,
    task_ref: &str,
    owner: Option<&str>,
    caller: Option<&str>,
    delegated: bool,
) -> Result<(), CommitError> {
    let Some(owner) = owner.filter(|owner| !owner.is_empty()) else {
        return Ok(());
    };
    let Some(caller) = caller else {
        return Err(CommitError::Refused {
            code: SESSION_REQUIRED,
            message: format!(
                "Cannot {action}: task {task_ref} is claimed by session '{owner}' and no \
                 session context is available."
            ),
            details: Some(json!({"claimed_by": owner})),
        });
    };
    if caller == owner || delegated {
        return Ok(());
    }
    Err(CommitError::Refused {
        code: TASK_CLAIM_CONFLICT,
        message: format!("Cannot {action}: task {task_ref} is claimed by session '{owner}'."),
        details: Some(json!({"claimed_by": owner, "message": SANCTIONED_PATH})),
    })
}

/// `has_delegated_agent_run`: an active run for the task links caller and owner.
const DELEGATED: &str = "SELECT 1 FROM agent_runs WHERE task_id::text = $1
     AND status IN ('pending', 'running')
     AND ((child_session_id::text = $2 AND parent_session_id::text = $3)
       OR (child_session_id::text = $3 AND parent_session_id::text = $2))
     LIMIT 1";

fn display_ref(id: &str, seq: Option<i32>) -> String {
    seq.map_or_else(|| id.to_owned(), |seq| format!("#{seq}"))
}

/// The identity an external call acts with.
#[derive(Clone, Copy)]
pub(crate) enum Verified<'a> {
    /// A session principal: the gateway-verified session, or the session an operator key or
    /// browser cookie names, with the project the call acts in. [`session_provenance`] checks
    /// it against the stored session before it gets any standing.
    Session { session: &'a str, project: &'a str },
    /// A sessionless operator key or browser cookie, scoped by its dispatcher.
    Operator { project: &'a str, machine: &'a str },
    /// No verified caller, scoped by its dispatcher. Python answers such a call without a
    /// session, so a session the call names gives it nothing.
    Anonymous { project: &'a str, machine: &'a str },
}

/// The Rust-only refusal for a call without verified provenance, under the tool's name.
fn caller_missing(tool: &str) -> CommitError {
    refused(CALLER_REQUIRED, format!("{tool} needs a verified caller."))
}

/// The dispatcher's project and machine, the scope of a call without a session; without them
/// the call has no proven scope.
fn dispatched_scope<'a>(
    ctx: &'a ToolContext,
    tool: &str,
) -> Result<(&'a str, &'a str), CommitError> {
    match (&ctx.project_id, &ctx.machine_id) {
        (Some(project), Some(machine)) => Ok((project, machine)),
        _ => Err(caller_missing(tool)),
    }
}

pub(crate) fn verified<'a>(ctx: &'a ToolContext, tool: &str) -> Result<Verified<'a>, CommitError> {
    let Some(caller) = &ctx.caller else {
        let (project, machine) = dispatched_scope(ctx, tool)?;
        return Ok(Verified::Anonymous { project, machine });
    };
    Ok(match caller {
        ToolCaller::Session {
            session_id,
            project_id,
            ..
        }
        | ToolCaller::Agent {
            session_id,
            project_id,
            ..
        } => Verified::Session {
            session: session_id.as_str(),
            project: project_id.as_str(),
        },
        // A call carrying a session is a Session principal, never Operator (tasks-family
        // "Principals"). Python lets an operator speak for the session it names
        // (`_speaks_for_caller`), with that session's standing and no more.
        ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } => {
            let (project, machine) = dispatched_scope(ctx, tool)?;
            match &ctx.session_id {
                Some(session) => Verified::Session { session, project },
                None => Verified::Operator { project, machine },
            }
        }
        ToolCaller::DaemonOwned { .. } => return Err(caller_missing(tool)),
    })
}

/// A Session principal's provenance: the dispatcher's session, project and machine and the
/// persisted session all agree with the verified session. Returns the session's machine, which
/// the checkout must also be on: Python judges that after the task reference.
pub(crate) async fn session_provenance(
    client: &Client,
    ctx: &ToolContext,
    session: &str,
    project: &str,
    tool: &str,
) -> Result<String, CommitError> {
    let (Some(dispatched_session), Some(dispatched_project), Some(dispatched_machine)) =
        (&ctx.session_id, &ctx.project_id, &ctx.machine_id)
    else {
        return Err(caller_missing(tool));
    };
    if dispatched_session.as_str() != session {
        return Err(refused(
            SCOPE_MISMATCH,
            format!("Dispatched session {dispatched_session} is not verified session {session}."),
        ));
    }
    if dispatched_project.as_str() != project {
        return Err(refused(
            SCOPE_MISMATCH,
            format!("Dispatched project {dispatched_project} is not verified project {project}."),
        ));
    }
    let Some((recorded_project, recorded_machine)) = session_scope(client, session).await? else {
        return Err(refused(
            SCOPE_MISMATCH,
            format!("Session {session} not found."),
        ));
    };
    if recorded_project.as_deref() != Some(project) {
        return Err(refused(
            SCOPE_MISMATCH,
            format!("Session {session} does not belong to project {project}."),
        ));
    }
    let Some(machine) = recorded_machine else {
        return Err(missing_machine(session));
    };
    if *dispatched_machine != machine {
        return Err(refused(
            MACHINE_MISMATCH,
            format!(
                "Dispatched machine {dispatched_machine} is not session {session}'s machine \
                 {machine}."
            ),
        ));
    }
    Ok(machine)
}

/// Admit an auto-link before any scan: the actor's lane, the scope and the checkout.
pub(crate) async fn authorize_auto_link(
    client: &Client,
    actor: Actor<'_>,
    request: &AutoLinkRequest<'_>,
) -> Result<AuthorizedAutoLink, CommitError> {
    let project = request.project_id;
    let current = request.machine_id;
    let cwd = request.cwd.and_then(Path::to_str);
    if request.cwd.is_some() && cwd.is_none() {
        return Err(refused(REPO_PATH, "project_path is not valid UTF-8"));
    }
    let (ctx, manager) = match actor {
        Actor::HookSessionEnd => {
            let session = request.session_id;
            if request.task_id.is_some() {
                return Err(refused(
                    SCOPE_MISMATCH,
                    "The session-end auto-link takes no task filter.",
                ));
            }
            let Some((session_project, session_machine)) = session_scope(client, session).await?
            else {
                return Err(refused(
                    SCOPE_MISMATCH,
                    format!("Session {session} not found."),
                ));
            };
            if session_project.as_deref() != Some(project) {
                return Err(refused(
                    SCOPE_MISMATCH,
                    format!("Session {session} does not belong to project {project}."),
                ));
            }
            let Some(machine) = session_machine else {
                return Err(missing_machine(session));
            };
            return project_scan(
                client,
                project,
                current,
                &machine,
                cwd,
                ClaimActor::DaemonLane,
            )
            .await;
        }
        Actor::External(ctx) => (ctx, None),
        Actor::Manager(ctx, manager) => (ctx, Some(manager)),
    };
    let principal = verified(ctx, AUTO_LINK)?;
    let (session, verified_project) = match principal {
        Verified::Session { session, project } => (Some(session), project),
        Verified::Operator { project, .. } | Verified::Anonymous { project, .. } => (None, project),
    };
    let operator = matches!(principal, Verified::Operator { .. });
    if let Some(session) = session
        && session != request.session_id
    {
        return Err(refused(
            SCOPE_MISMATCH,
            format!(
                "Verified session {session} cannot act for session {}.",
                request.session_id
            ),
        ));
    }
    if verified_project != project {
        return Err(refused(
            SCOPE_MISMATCH,
            format!("Verified project {verified_project} cannot act in project {project}."),
        ));
    }
    // Provenance holds before any lane, for every operation.
    let caller_machine = match principal {
        Verified::Session { session, project } => {
            session_provenance(client, ctx, session, project, AUTO_LINK).await?
        }
        Verified::Operator { machine, .. } | Verified::Anonymous { machine, .. } => {
            machine.to_owned()
        }
    };
    let Some(reference) = request.task_id else {
        if caller_machine != current {
            return Err(machine_mismatch(project, &caller_machine, current));
        }
        if !operator {
            return Err(refused(COORDINATOR_LANE, COORDINATOR_ONLY));
        }
        return project_scan(
            client,
            project,
            current,
            &caller_machine,
            cwd,
            ClaimActor::Operator,
        )
        .await;
    };
    let task = named_task(
        client,
        reference,
        project,
        current,
        &caller_machine,
        cwd,
        "Invalid task_id: ",
    )
    .await?;
    let claim_actor = if operator {
        ClaimActor::Operator
    } else {
        caller_claim(client, &task, session, manager, AUTO_LINK).await?
    };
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

/// A task a caller named, with the validated checkout of the task's own project.
#[derive(Debug)]
struct NamedTask {
    id: String,
    /// The task's project: a UUID names a task in any project.
    project: String,
    seq: Option<i32>,
    display_ref: String,
    owner: Option<String>,
    checkout: PathBuf,
}

/// Resolve the caller's task reference in its project, then the task's checkout, in
/// Python's order. `missing` prefixes the refusal for a task gone after resolution.
async fn named_task(
    client: &Client,
    reference: &str,
    project: &str,
    current: &str,
    caller_machine: &str,
    project_path: Option<&str>,
    missing: &str,
) -> Result<NamedTask, CommitError> {
    let id = match resolve_mcp_task_reference(client, reference, Some(project)).await? {
        Ok(id) => id,
        Err(message) => {
            return Err(refused(INVALID_TASK, format!("Invalid task_id: {message}")));
        }
    };
    let Some(row) = client
        .query_opt(
            "SELECT project_id::text, seq_num, claimed_by_session_id::text
             FROM tasks WHERE id::text = $1",
            &[&id],
        )
        .await?
    else {
        return Err(refused(
            INVALID_TASK,
            format!("{missing}Task {reference} not found"),
        ));
    };
    let task_project: String = row.try_get(0)?;
    let seq: Option<i32> = row.try_get(1)?;
    let owner: Option<String> = row.try_get(2)?;
    let scope = CheckoutScope {
        task_id: &id,
        project_id: project,
        current_machine: current,
        caller_machine: Some(caller_machine),
        project_path,
    };
    let checkout = resolve_task_repo_path(client, &scope)
        .await?
        .map_err(|refusal| path_refusal(refusal, &task_project, caller_machine, current))?;
    Ok(NamedTask {
        display_ref: display_ref(&id, seq),
        id,
        project: task_project,
        seq,
        owner,
        checkout,
    })
}

/// The caller's claim standing on `task` for `tool`: a session needs the claim, no claim, a
/// delegation from the holder or a grant already admitted as `manager`; a call without a
/// session needs no claim. The service rechecks the returned actor under the task row lock.
async fn caller_claim(
    client: &Client,
    task: &NamedTask,
    session: Option<&str>,
    manager: Option<ClaimManager>,
    tool: &str,
) -> Result<ClaimActor, CommitError> {
    if let Some(manager) = manager {
        return Ok(ClaimActor::Manager(manager));
    }
    let owner = task.owner.as_deref();
    let delegated = match (owner, session) {
        (Some(owner), Some(session)) if owner != session => client
            .query_opt(DELEGATED, &[&task.id, &session, &owner])
            .await?
            .is_some(),
        _ => false,
    };
    claim_decision(tool, &task.display_ref, owner, session, delegated)?;
    Ok(ClaimActor::Caller(session.map(str::to_owned)))
}

/// Admit a project-wide scan in the project's validated checkout.
async fn project_scan(
    client: &Client,
    project: &str,
    current: &str,
    caller_machine: &str,
    cwd: Option<&str>,
    claim_actor: ClaimActor,
) -> Result<AuthorizedAutoLink, CommitError> {
    let name = project_name(client, project).await?;
    let scope = ProjectCheckoutScope {
        project_id: project,
        current_machine: current,
        caller_machine: Some(caller_machine),
        project_path: cwd,
        // The tool's scan takes a path under any registered root, as Python's does; the
        // session-end lane stays in its own project.
        any_registered_root: claim_actor == ClaimActor::Operator,
    };
    let checkout = resolve_project_repo_path(client, &scope)
        .await?
        .map_err(|refusal| path_refusal(refusal, project, caller_machine, current))?;
    Ok(AuthorizedAutoLink {
        project_id: project.to_owned(),
        project_name: name,
        task: None,
        cwd: checkout,
        claim_actor,
    })
}

/// Refuse a mutation of a task claimed by another session, inside the writer's transaction.
/// A [`ClaimManager`]'s grant is read again here and held until that transaction ends, so the
/// writer takes [`ClaimActor::lock_transition`] before any other lock.
pub(crate) async fn require_claim_authority(
    tx: &Transaction<'_>,
    task_id: &str,
    actor: &ClaimActor,
    action: &str,
) -> Result<(), CommitError> {
    // FOR SHARE holds the claim still until the writer's link commits.
    let Some(row) = tx
        .query_opt(
            "SELECT seq_num, claimed_by_session_id::text FROM tasks WHERE id::text = $1
             FOR SHARE",
            &[&task_id],
        )
        .await?
    else {
        return Err(refused(
            INVALID_TASK,
            format!("Invalid task_id: Task {task_id} not found"),
        ));
    };
    let caller = match actor {
        ClaimActor::DaemonLane | ClaimActor::Operator => return Ok(()),
        ClaimActor::Caller(caller) => caller.clone(),
        ClaimActor::Manager(manager) => Some(manager.session.to_string()),
    };
    let caller = caller.as_deref();
    let seq: Option<i32> = row.try_get(0)?;
    let owner: Option<String> = row.try_get(1)?;
    let delegated = match (owner.as_deref(), caller) {
        (Some(owner), Some(caller)) if owner != caller => {
            tx.query_opt(DELEGATED, &[&task_id, &caller, &owner])
                .await?
                .is_some()
                || match actor {
                    ClaimActor::Manager(manager) => manager.holds_grant(tx).await,
                    _ => false,
                }
        }
        _ => false,
    };
    claim_decision(
        action,
        &display_ref(task_id, seq),
        owner.as_deref(),
        caller,
        delegated,
    )
}

/// `normalize_task_checkout_root`: absolute, `~` expanded, resolved without requiring the
/// path to exist (`Path.resolve(strict=False)`).
pub(crate) fn normalize_checkout_root(value: &str) -> Option<String> {
    if value.trim().is_empty() {
        return None;
    }
    let expanded = match (value.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(home).join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(value),
    };
    if !expanded.is_absolute() {
        return None;
    }
    resolve_in_order(&expanded).to_str().map(str::to_owned)
}

/// One step of [`resolve_in_order`]: a path component, or the end of a link's expansion.
enum Pending {
    Part(PathBuf),
    LinkDone(PathBuf),
}

/// `posixpath.realpath(strict=False)`: components resolve in order. An existing prefix is
/// replaced by its canonical target before the next `..` applies, a dangling symlink is
/// replaced by its target text (cached once its expansion ends), and a missing tail or a
/// link met again inside its own expansion (a loop) keeps its spelling. Each link expands at
/// most once, so the walk is bounded.
fn resolve_in_order(path: &Path) -> PathBuf {
    let parts = |path: &Path| -> Vec<Pending> {
        path.components()
            .rev()
            .map(|part| Pending::Part(PathBuf::from(part.as_os_str())))
            .collect()
    };
    let mut pending = parts(path);
    // `None` while the link's expansion is in progress, then its resolution.
    let mut links: BTreeMap<PathBuf, Option<PathBuf>> = BTreeMap::new();
    let mut resolved = PathBuf::new();
    while let Some(step) = pending.pop() {
        let part = match step {
            Pending::LinkDone(link) => {
                links.insert(link, Some(resolved.clone()));
                continue;
            }
            Pending::Part(part) => part,
        };
        match part.components().next() {
            None | Some(Component::CurDir) => {}
            Some(Component::ParentDir) => {
                resolved.pop();
            }
            Some(_) => {
                resolved.push(&part);
                if let Ok(canonical) = std::fs::canonicalize(&resolved) {
                    resolved = canonical;
                    continue;
                }
                match links.get(&resolved) {
                    Some(Some(cached)) => resolved = cached.clone(),
                    // Met again inside its own expansion: a loop keeps the link's spelling.
                    Some(None) => {}
                    None => {
                        if let Ok(target) = std::fs::read_link(&resolved) {
                            links.insert(resolved.clone(), None);
                            pending.push(Pending::LinkDone(resolved.clone()));
                            resolved.pop();
                            pending.extend(parts(&target));
                        }
                    }
                }
            }
        }
    }
    resolved
}

/// `task_edit_path_covers`.
fn covers(parent: &str, child: &str) -> bool {
    parent == "."
        || parent == child
        || child.starts_with(&format!("{}/", parent.trim_end_matches('/')))
}

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// `assert_task_edit_paths_available` over the claim owner's session variables: refuse
/// paths live-attributed to another task the owner holds.
// The caller normalizes the checkout once so both reads check the same ledger key.
fn commit_paths_available(
    owner_variables: &Map<String, Value>,
    task_id: &str,
    paths: &BTreeSet<String>,
    checkout_root: Option<&str>,
    commit_path_times: Option<&BTreeMap<String, f64>>,
) -> Result<(), LivePathConflict> {
    if paths.is_empty() {
        return Ok(());
    }
    let root = checkout_root.unwrap_or_default();
    let Some(claimed) = object(owner_variables.get("claimed_tasks")) else {
        return Ok(());
    };
    let live = object(owner_variables.get("task_live_edit_starts"));
    for (other, reference) in claimed {
        if other == task_id {
            continue;
        }
        let by_checkout = object(live.and_then(|live| live.get(other)));
        let starts = object(by_checkout.and_then(|checkouts| checkouts.get(root)));
        let owned: BTreeSet<&str> = match checkout_root {
            Some(_) => starts
                .into_iter()
                .flat_map(Map::keys)
                .map(String::as_str)
                .collect(),
            None => by_checkout
                .into_iter()
                .flat_map(Map::values)
                .filter_map(Value::as_object)
                .flat_map(Map::keys)
                .map(String::as_str)
                .collect(),
        };
        let overlap: Vec<&str> = owned
            .into_iter()
            .filter(|path| {
                paths
                    .iter()
                    .any(|other| covers(path, other) || covers(other, path))
            })
            .filter(|path| {
                let Some(times) = commit_path_times else {
                    return true;
                };
                let start = starts
                    .and_then(|starts| starts.get(*path))
                    .and_then(Value::as_f64);
                // Git timestamps cover a whole second; same-second order is unproven.
                !matches!(
                    (start, times.get(*path)),
                    (Some(start), Some(commit)) if start >= commit + 1.0
                )
            })
            .collect();
        if !overlap.is_empty() {
            let reference = match reference {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            return Err(LivePathConflict {
                task_id: other.clone(),
                reference,
                paths: overlap.join(", "),
            });
        }
    }
    Ok(())
}

fn commit_path_refusal(message: &str) -> CommitError {
    refused(
        COMMIT_PATHS,
        format!("Cannot link or close this commit; split changes by task. {message}"),
    )
}

/// `assert_auto_link_commit_available`: check one discovered commit before it is linked.
pub(crate) async fn auto_link_commit_available(
    tx: &Transaction<'_>,
    task_id: &str,
    commit_sha: &str,
    checkout: &Path,
) -> Result<(), CommitError> {
    let Some(owner) = claim_holder(tx, task_id).await? else {
        return Ok(());
    };
    // A Git argument, never an option: only a hex object name is proof material.
    if !(4..=64).contains(&commit_sha.len()) || !commit_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(refused(COMMIT_PATHS, UNPROVEN_DISCOVERY));
    }
    let root = std::fs::canonicalize(checkout).unwrap_or_else(|_| checkout.to_owned());
    let git = DaemonGit::new();
    // The same strict every-parent collector direct link uses.
    let commit = collect_commit_paths(&git, &root, commit_sha)
        .await
        .map_err(|_| refused(COMMIT_PATHS, UNPROVEN_DISCOVERY))?;
    held_paths_available(tx, &owner, task_id, &root, &commit).await
}

/// The task's claim holder under a shared row lock; `None` when unclaimed or absent.
async fn claim_holder(tx: &Transaction<'_>, task_id: &str) -> Result<Option<String>, CommitError> {
    let row = tx
        .query_opt(
            "SELECT claimed_by_session_id::text FROM tasks WHERE id::text = $1 FOR SHARE",
            &[&task_id],
        )
        .await?;
    Ok(match row {
        Some(row) => row.try_get::<_, Option<String>>(0)?,
        None => None,
    })
}

/// `assert_task_commit_paths_available_async`: the `commit`'s paths may not overlap a path
/// the claim holder `owner` is live-editing for another task, unless that edit began a full
/// second after the commit.
async fn held_paths_available(
    tx: &Transaction<'_>,
    owner: &str,
    task_id: &str,
    root: &Path,
    commit: &CommitPaths,
) -> Result<(), CommitError> {
    let paths = &commit.paths;
    let variables = owner_variables(tx, owner).await?;
    let root = normalize_checkout_root(&root.to_string_lossy()).unwrap_or_default();
    let Err(conflict) = commit_paths_available(&variables, task_id, paths, Some(&root), None)
    else {
        return Ok(());
    };
    // `assert_task_commit_paths_available_async`: an edit begun after the commit is free.
    let Some(stamp) = commit.committed else {
        let message = conflict
            .message_in(tx, owner, &root)
            .await
            .unwrap_or_else(|_| conflict.to_string());
        return Err(commit_path_refusal(&format!(
            "{message} Cannot prove overlapping paths' commit chronology."
        )));
    };
    // The one commit changes every collected path, against one parent or another.
    let times: BTreeMap<String, f64> = paths.iter().map(|path| (path.clone(), stamp)).collect();
    let Err(conflict) =
        commit_paths_available(&variables, task_id, paths, Some(&root), Some(&times))
    else {
        return Ok(());
    };
    if !root.is_empty()
        && let Ok(Some(filtered)) = edit_provenance::without_misattributed_starts(
            tx, owner, task_id, &root, paths, &variables,
        )
        .await
        && commit_paths_available(&filtered, task_id, paths, Some(&root), Some(&times)).is_ok()
    {
        return Ok(());
    }
    let message = conflict
        .message_in(tx, owner, &root)
        .await
        .unwrap_or_else(|_| conflict.to_string());
    Err(commit_path_refusal(&message))
}

/// The claim owner's stored session variables.
async fn owner_variables(
    tx: &Transaction<'_>,
    owner: &str,
) -> Result<Map<String, Value>, CommitError> {
    let row = tx
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id::text = $1",
            &[&owner],
        )
        .await?;
    Ok(match row {
        Some(row) => match row.try_get::<_, Option<Value>>(0)? {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        },
        None => Map::new(),
    })
}

/// The daemon-internal session-end auto-link lane (HOOK-1). No externally dispatched path
/// may call it; tool calls go through [`auto_link_session_commits`].
///
/// Its provenance is the session record: the ended session must exist, its project and
/// machine must match the request, the request takes no task filter, and the checkout must
/// lie inside a registered root of that project on that machine. Admission precedes every
/// Git call.
pub async fn auto_link_commits(
    pool: &Pool,
    request: &AutoLinkRequest<'_>,
) -> Result<AutoLinkResult, CommitError> {
    auto_link(pool, Actor::HookSessionEnd, request, &DaemonGit::new()).await
}

/// The `auto_link_commits` tool, under the dispatcher's verified caller context.
pub async fn auto_link_session_commits(
    pool: &Pool,
    ctx: &ToolContext,
    request: &AutoLinkRequest<'_>,
) -> Result<AutoLinkResult, CommitError> {
    auto_link(pool, Actor::External(ctx), request, &DaemonGit::new()).await
}

/// Admit the request on a pooled connection, returned before the service takes its own.
async fn admit_auto_link(
    pool: &Pool,
    actor: Actor<'_>,
    request: &AutoLinkRequest<'_>,
) -> Result<AuthorizedAutoLink, CommitError> {
    let client = pool.get().await.map_err(TransactionError::from)?;
    authorize_auto_link(&client, actor, request).await
}

/// Admit the request, then scan and link through the private service with `git`.
async fn auto_link(
    pool: &Pool,
    actor: Actor<'_>,
    request: &AutoLinkRequest<'_>,
    git: &DaemonGit,
) -> Result<AutoLinkResult, CommitError> {
    let admitted = match (admit_auto_link(pool, actor, request).await, actor) {
        (Err(refusal), Actor::External(ctx)) => {
            let machine = request.machine_id;
            let manager = ClaimManager::admit(pool, ctx, AUTO_LINK, machine, refusal).await?;
            admit_auto_link(pool, Actor::Manager(ctx, manager), request).await?
        }
        (admitted, _) => admitted?,
    };
    super::service::auto_link_authorized(pool, &admitted, request.since, git).await
}

pub(super) mod task_commit;

#[cfg(test)]
#[path = "authority/tests.rs"]
mod tests;
