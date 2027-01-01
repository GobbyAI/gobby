//! Dormant database-only checkout attribution tools.

use crate::checkout_gate::{Gate, Principal, admit, failure, machine_mismatch, resolve};
use crate::deletion::Kind;
use gobby_core::{
    domain_error::DomainError,
    family::FamilyContext,
    postgres_pool::{Transaction, TransactionError},
    session_ref::{SessionRefError, py_int, py_isdigit, python_uuid},
};
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Copy)]
enum Action {
    Claim,
    Release,
    Link,
}

fn operation(server: &str, tool: &str) -> Option<(Kind, Action)> {
    Some(match (server, tool) {
        ("gobby-worktrees", "claim_worktree") => (Kind::Worktree, Action::Claim),
        ("gobby-worktrees", "release_worktree") => (Kind::Worktree, Action::Release),
        ("gobby-worktrees", "link_task_to_worktree") => (Kind::Worktree, Action::Link),
        ("gobby-clones", "claim_clone") => (Kind::Clone, Action::Claim),
        ("gobby-clones", "release_clone") => (Kind::Clone, Action::Release),
        ("gobby-clones", "link_task_to_clone") => (Kind::Clone, Action::Link),
        _ => return None,
    })
}

struct Request<'a> {
    kind: Kind,
    action: Action,
    gate: Gate,
    /// The project `#N` references resolve in.
    project: Option<Uuid>,
    current_session: Option<Uuid>,
    reference: &'a str,
    target: Option<&'a str>,
}

pub(crate) async fn mcp(
    context: &FamilyContext,
    project: Option<Uuid>,
    caller: &Principal,
    current_session: Option<Uuid>,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> Option<Result<Value, DomainError>> {
    let (kind, action) = operation(server, tool)?;
    let id_key = match kind {
        Kind::Worktree => "worktree_id",
        Kind::Clone => "clone_id",
    };
    let target_key = match (kind, action) {
        (Kind::Worktree, Action::Claim) => Some("session_id"),
        (_, Action::Link) => Some("task_id"),
        _ => None,
    };
    let Some(reference) = arguments[id_key].as_str() else {
        return Some(Ok(failure(format!("{id_key} must be a string"))));
    };
    let target = match target_key {
        Some(key) => match arguments[key].as_str() {
            Some(reference) => Some(reference),
            None => return Some(Ok(failure(format!("{key} must be a string")))),
        },
        None => None,
    };
    // Only a confined caller reads the gate's project, and it always has one.
    let (pool, gate) = match admit(context, project.unwrap_or(Uuid::nil()), caller) {
        Ok(admitted) => admitted,
        Err(response) => return Some(response),
    };
    let request = Request {
        kind,
        action,
        gate,
        project,
        current_session,
        reference,
        target,
    };
    Some(
        pool.transaction(None, async |tx| attribute(tx, request).await)
            .await
            .map_err(DomainError::internal),
    )
}

async fn attribute(tx: &Transaction<'_>, request: Request<'_>) -> Result<Value, TransactionError> {
    let Request {
        kind,
        action,
        gate,
        project,
        current_session,
        reference,
        target,
    } = request;
    let Gate {
        confined, local, ..
    } = gate;
    if let Some(refusal) = gate.machine(tx).await? {
        return Ok(refusal);
    }
    if matches!((kind, action), (Kind::Clone, Action::Claim)) && current_session.is_none() {
        return Ok(failure("No session context available"));
    }

    let table = match kind {
        Kind::Worktree => "worktrees",
        Kind::Clone => "clones",
    };
    let row = match resolve(tx, &gate, kind, reference).await? {
        Ok(row) => row,
        Err(refusal) => return Ok(refusal.into_value()),
    };
    let id = row.id;
    let row_project = row.project;
    let branch = row.branch;
    let prior_session = row.agent_session;

    let session = match action {
        Action::Claim => {
            let session = match target {
                Some(reference) => match resolve_session_ref(tx, reference, project).await? {
                    SessionReference::Found(id) => id,
                    // Prefix resolution can find candidates outside the confined project.
                    _ if confined => return Ok(failure("Session not found")),
                    outcome => match project {
                        Some(project) => return Ok(session_refusal(outcome, reference, project)),
                        None => match outcome.or_python_error(reference, None) {
                            Ok(id) => id,
                            Err(error) => return Ok(failure(error)),
                        },
                    },
                },
                // Only clone claim omits the explicit target and it requires a session above.
                None => match current_session {
                    Some(id) => id,
                    None => return Ok(failure("No session context available")),
                },
            };
            let failed = || match (kind, prior_session) {
                (Kind::Worktree, Some(owner)) => {
                    failure(format!("Worktree already claimed by session '{owner}'"))
                }
                (Kind::Worktree, None) => failure("Failed to claim worktree"),
                (Kind::Clone, Some(owner)) => {
                    failure(format!("Clone already claimed by session '{owner}'"))
                }
                (Kind::Clone, None) => failure("Clone already claimed"),
            };
            let Some(target_row) = tx
                .query_opt(
                    "SELECT machine_id, project_id FROM sessions WHERE id=$1 FOR SHARE",
                    &[&session],
                )
                .await?
            else {
                return Ok(failed());
            };
            let target_machine = target_row.try_get(0)?;
            if confined && Some(target_row.try_get::<_, Uuid>(1)?) != project {
                return Ok(failure("Session not found"));
            }
            if target_machine != local {
                return Ok(machine_mismatch("session", session, target_machine, local));
            }
            if current_session == Some(session)
                && let Some(refusal) = frozen_refusal(
                    tx,
                    &format!("claim_{}", kind.name()),
                    Some((kind, id)),
                    session,
                    local,
                )
                .await?
            {
                return Ok(refusal);
            }

            let sql = match kind {
                Kind::Worktree => {
                    "UPDATE worktrees SET agent_session_id=$2,last_activity_at=now(),updated_at=now() WHERE id=$1 AND (agent_session_id IS NULL OR agent_session_id=$2) AND status IS DISTINCT FROM 'deleting'"
                }
                Kind::Clone => {
                    "UPDATE clones SET agent_session_id=$2,cleanup_after=NULL,updated_at=now() WHERE id=$1 AND (agent_session_id IS NULL OR agent_session_id=$2) AND status<>'cleanup'"
                }
            };
            if tx.execute(sql, &[&id, &session]).await? == 0 {
                return Ok(failed());
            }
            Some(session)
        }
        Action::Release => {
            tx.execute(
                &format!("UPDATE {table} SET agent_session_id=NULL,updated_at=now() WHERE id=$1"),
                &[&id],
            )
            .await?;
            prior_session
        }
        Action::Link => {
            if matches!(kind, Kind::Worktree) && branch.is_none() {
                return Ok(failure(format!(
                    "Detached worktree '{id}' cannot be linked to a task"
                )));
            }
            let reference = target.unwrap_or_default();
            let task = match project {
                Some(project) => resolve_task(tx, reference, project, confined).await?,
                None => crate::checkout_create::resolve(tx, reference, None).await?,
            };
            let task = match task {
                Ok(task) => task,
                Err(error) => return Ok(failure(error)),
            };
            tx.execute(
                &format!("UPDATE {table} SET task_id=$2,updated_at=now() WHERE id=$1"),
                &[&id, &task],
            )
            .await?;
            return Ok(json!({}));
        }
    };
    match kind {
        Kind::Clone => Ok(json!({})),
        Kind::Worktree => {
            let event = match action {
                Action::Claim => "worktree_claimed",
                Action::Release => "worktree_released",
                Action::Link => unreachable!("link does not have an event"),
            };
            Ok(
                json!({"event": {"event_type": event, "worktree_id": id, "project_id": row_project, "branch_name": branch, "session_id": session}}),
            )
        }
    }
}

/// Python's `frozen_workspace_refusal` (`agents/frozen_workspace.py:44-86`) for a session
/// in a live agent run: a claim of a checkout other than the run's bound one, or a create
/// (`claimed` is `None`) the caller has already found to be for the session's own task.
pub(crate) async fn frozen_refusal(
    tx: &Transaction<'_>,
    action: &str,
    claimed: Option<(Kind, Uuid)>,
    session: Uuid,
    local: Uuid,
) -> Result<Option<Value>, TransactionError> {
    let Some(row) = tx
        .query_opt(
            "SELECT r.id,r.worktree_id,r.clone_id,w.worktree_path,c.clone_path FROM agent_runs r \
         LEFT JOIN worktrees w ON w.id=r.worktree_id AND w.machine_id=$2 \
         LEFT JOIN clones c ON c.id=r.clone_id AND c.machine_id=$2 \
         WHERE r.child_session_id=$1 AND r.status IN ('queued','running','pending') \
         ORDER BY r.created_at DESC LIMIT 1",
            &[&session, &local],
        )
        .await?
    else {
        return Ok(None);
    };
    let run: Uuid = row.try_get(0)?;
    let worktree: Option<Uuid> = row.try_get(1)?;
    let clone: Option<Uuid> = row.try_get(2)?;
    if let Some((kind, checkout)) = claimed {
        let bound = match kind {
            Kind::Worktree => worktree,
            Kind::Clone => clone,
        };
        if bound == Some(checkout) {
            return Ok(None);
        }
    }
    let workspace = if let Some(id) = worktree {
        row.try_get::<_, Option<String>>(3)?
            .unwrap_or_else(|| format!("worktree {id}"))
    } else if let Some(id) = clone {
        row.try_get::<_, Option<String>>(4)?
            .unwrap_or_else(|| format!("clone {id}"))
    } else {
        "the checkout it launched in".to_owned()
    };
    Ok(Some(json!({
        "success": false,
        "error_code": "run_workspace_frozen",
        "error": format!("{action} refused: agent run {run} has its gcode code-index overlay and \
            SRT write scope frozen at launch to {workspace}. A workspace it creates or claims mid-run \
            stays outside both (gcode code_overlay_mismatch, writes denied). Branch inside the bound \
            workspace instead (git switch -c <branch> <base>), or ask the launch owner to resume this \
            session bound to the other workspace."),
    })))
}

fn session_refusal(outcome: SessionReference, reference: &str, project: Uuid) -> Value {
    let unqualified = reference.strip_prefix('#').unwrap_or(reference);
    let qualified = reference
        .rsplit_once('#')
        .filter(|(name, seq)| !name.is_empty() && py_isdigit(seq));
    let error = match outcome {
        SessionReference::NotFound if reference.is_empty() => SessionRefError::Empty,
        SessionReference::NotFound if qualified.is_some() => {
            let (name, seq) = qualified.unwrap_or_default();
            match py_int(seq) {
                Ok(seq) => SessionRefError::NotInNamedProject {
                    project: name.to_owned(),
                    seq,
                },
                Err(error) => error,
            }
        }
        SessionReference::NotFound if py_isdigit(unqualified) => match py_int(unqualified) {
            Ok(seq) => SessionRefError::NotInProject { seq },
            Err(error) => error,
        },
        SessionReference::UnknownProject(name) => SessionRefError::ProjectNotFound {
            reference: reference.to_owned(),
            project: name,
        },
        SessionReference::Ambiguous(ids) => {
            let ids: Vec<_> = ids.into_iter().map(|id| id.to_string()).collect();
            if python_uuid(reference).is_some() {
                SessionRefError::AmbiguousExternalId {
                    reference: reference.to_owned(),
                    ids,
                    project: Some(project.to_string()),
                }
            } else if ids.iter().all(|id| id.starts_with(reference)) {
                SessionRefError::AmbiguousPrefix {
                    reference: reference.to_owned(),
                    ids,
                }
            } else {
                SessionRefError::AmbiguousExternalPrefix {
                    reference: reference.to_owned(),
                    ids,
                    project: Some(project.to_string()),
                }
            }
        }
        _ => SessionRefError::NotFound {
            reference: reference.to_owned(),
        },
    };
    failure(error.to_string())
}

pub(crate) async fn resolve_task(
    tx: &Transaction<'_>,
    reference: &str,
    project: Uuid,
    confined: bool,
) -> Result<Result<Uuid, String>, TransactionError> {
    // Numbered and path references use the selected project. Python's checkout
    // tools also accept a direct task UUID across projects.
    let short = reference
        .split_once('#')
        .or_else(|| py_isdigit(reference).then_some(("", reference)));
    let (row, missing) = if let Some((qualifier, number)) = short {
        let number = number.trim();
        let digits = number.strip_prefix(['+', '-']).unwrap_or(number);
        if digits.is_empty() {
            return Ok(Err(format!("Invalid seq_num format: {reference}")));
        }
        let Ok(sequence) = py_int(digits) else {
            return Ok(Err(format!("Invalid seq_num format: {reference}")));
        };
        if number.starts_with('-') || sequence == "0" {
            return Ok(Err(format!(
                "Invalid seq_num: {reference} (must be positive)"
            )));
        }
        if !qualifier.is_empty() {
            let Some(row) = tx
                .query_opt("SELECT name FROM projects WHERE id=$1", &[&project])
                .await?
            else {
                return Ok(Err(format!(
                    "Task reference '{reference}' has no scoped project"
                )));
            };
            let name: &str = row.try_get(0)?;
            if name != qualifier {
                return Ok(Err(format!(
                    "Task reference '{reference}' does not match scoped project '{name}'"
                )));
            }
        }
        let missing = if reference.contains('#') {
            format!("Task {reference} not found in project")
        } else {
            format!("Task #{reference} not found in project")
        };
        let Ok(sequence) = sequence.parse::<i32>() else {
            return Ok(Err(missing));
        };
        (
            tx.query_opt(
                "SELECT id FROM tasks WHERE project_id=$1 AND seq_num=$2 FOR KEY SHARE",
                &[&project, &sequence],
            )
            .await?,
            missing,
        )
    } else if reference.contains('.') && reference.split('.').all(py_isdigit) {
        (
            tx.query_opt(
                "SELECT id FROM tasks WHERE project_id=$1 AND path_cache=$2 FOR KEY SHARE",
                &[&project, &reference],
            )
            .await?,
            format!("Task with path '{reference}' not found in project"),
        )
    } else {
        let missing = format!("Task with UUID '{reference}' not found");
        let Ok(id) = reference.parse::<Uuid>() else {
            return Ok(Err(missing));
        };
        let scope = confined.then_some(project);
        (tx.query_opt("SELECT id FROM tasks WHERE id=$1 AND ($2::uuid IS NULL OR project_id=$2) FOR KEY SHARE", &[&id, &scope]).await?, missing)
    };
    match row {
        Some(row) => Ok(Ok(row.try_get(0)?)),
        None => Ok(Err(missing)),
    }
}
