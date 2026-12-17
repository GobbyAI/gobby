//! Dormant worktree status tools: abandon, reactivate, mark merged and set note.

use std::path::PathBuf;

use crate::checkout_gate::{Gate, Refusal, admit, failure, resolve};
use crate::checkout_queries::qualified;
use crate::deletion::Kind;
use chrono::{DateTime, SubsecRound, Utc};
use gobby_core::{
    admission::Caller,
    capabilities::holds_capability,
    domain_error::DomainError,
    family::FamilyContext,
    git_checkout::Checkout,
    postgres_pool::{Pool, Transaction, TransactionError},
};
use gobby_templates::{DefinitionUnread, enabled_definition};
use serde_json::{Value, json};
use uuid::Uuid;

/// The capability Python's `set_worktree_note` requires of its caller's definition.
const NOTE_CAPABILITY: &str = "manage_worktree_notes";

#[derive(Clone, Copy)]
enum Action {
    Abandon,
    Reactivate,
    MarkMerged,
    SetNote,
}

fn operation(server: &str, tool: &str) -> Option<Action> {
    Some(match (server, tool) {
        ("gobby-worktrees", "abandon_worktree") => Action::Abandon,
        ("gobby-worktrees", "reactivate_worktree") => Action::Reactivate,
        ("gobby-worktrees", "mark_worktree_merged") => Action::MarkMerged,
        ("gobby-worktrees", "set_worktree_note") => Action::SetNote,
        _ => return None,
    })
}

/// Every argument the tool's schema lists, all strings, and the required ones.
fn schema_keys(action: Action) -> (&'static [&'static str], &'static [&'static str]) {
    match action {
        Action::SetNote => (
            &["worktree_id", "owner", "next_action", "blocker", "eta"],
            &["worktree_id", "owner", "next_action", "blocker"],
        ),
        _ => (&["worktree_id"], &["worktree_id"]),
    }
}

/// The proxy's schema refusal for a provided argument that is not a string. The gdaemon
/// intercept runs Python's full argument check against registered schemas; this covers a
/// call that reaches the family without it.
fn invalid_arguments(action: Action, server: &str, tool: &str, arguments: &Value) -> Option<Value> {
    let (properties, required) = schema_keys(action);
    let validation_errors: Vec<String> = properties
        .iter()
        .filter_map(|key| {
            let got = match arguments.get(*key)? {
                Value::String(_) => return None,
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(number) if number.as_f64().is_some_and(|n| n.fract() != 0.0) => {
                    "number"
                }
                Value::Number(_) => "integer",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            Some(format!(
                "Invalid type for parameter '{key}': expected string, got {got}"
            ))
        })
        .collect();
    if validation_errors.is_empty() {
        return None;
    }
    let properties: serde_json::Map<String, Value> = properties
        .iter()
        .map(|key| ((*key).to_owned(), json!({"type": "string"})))
        .collect();
    Some(json!({
        "success": false,
        // Python's list repr: each error holds a single quote, so each is double-quoted.
        "error": format!("Invalid arguments: [\"{}\"]", validation_errors.join("\", \"")),
        "error_code": "INVALID_ARGUMENTS",
        "validation_errors": validation_errors,
        "server_name": server,
        "tool_name": tool,
        "hint": "Review the schema for the accepted arguments.",
        "schema": {"type": "object", "properties": properties, "required": required},
    }))
}

pub(crate) async fn mcp(
    context: &FamilyContext,
    project: Uuid,
    caller: &Caller,
    current_session: Option<Uuid>,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> Option<Result<Value, DomainError>> {
    let action = operation(server, tool)?;
    if let Some(refusal) = invalid_arguments(action, server, tool, arguments) {
        return Some(Ok(refusal));
    }
    if let Some(key) = schema_keys(action)
        .1
        .iter()
        .find(|key| !arguments[**key].is_string())
    {
        return Some(Ok(failure(format!("{key} must be a string"))));
    }
    let (pool, gate) = match admit(context, project, caller) {
        Ok(admitted) => admitted,
        Err(response) => return Some(response),
    };
    Some(run(&pool, gate, action, current_session, arguments).await)
}

/// What the first transaction leaves for Git to check before a worktree is marked merged. The
/// write transaction marks the row only while these stored values are unchanged.
struct Merge {
    id: Uuid,
    branch: String,
    base: Option<String>,
    path: Option<String>,
    repo: Option<PathBuf>,
}

enum Step {
    Done(Value),
    Merge(Merge),
}

async fn run(
    pool: &Pool,
    gate: Gate,
    action: Action,
    current_session: Option<Uuid>,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let may_write = match action {
        Action::SetNote => may_write_notes(pool, current_session, gate.local).await?,
        _ => false,
    };
    let reference = arguments["worktree_id"].as_str().unwrap_or_default();
    let step = pool
        .transaction(None, async |tx| {
            update(tx, &gate, action, may_write, reference, arguments).await
        })
        .await
        .map_err(DomainError::internal)?;
    let merge = match step {
        Step::Done(value) => return Ok(value),
        Step::Merge(merge) => merge,
    };
    match git_merged(&merge).await {
        None => return Ok(failure("Git manager not available")),
        Some(true) => {}
        Some(false) => {
            return Ok(failure(format!(
                "Cannot mark worktree as merged: branch '{}' is not merged into '{}'",
                merge.branch,
                merge.base.as_deref().unwrap_or_default()
            )));
        }
    }
    // Git ran without the row lock: admit and resolve again, then write only if the row still
    // holds what Git checked and no removal has reserved it.
    pool.transaction(None, async |tx| -> Result<Value, TransactionError> {
        if let Some(refusal) = gate.machine(tx).await? {
            return Ok(refusal);
        }
        let row = match resolve(tx, &gate, Kind::Worktree, &merge.id.to_string()).await? {
            Ok(row) => row,
            Err(refusal) => return Ok(refusal.into_value()),
        };
        let updated = tx
            .execute(
                "UPDATE worktrees SET status='merged',merged_at=now(),cleanup_after=now(),updated_at=now() \
                 WHERE id=$1 AND machine_id=$2 AND status IS DISTINCT FROM 'deleting' \
                 AND branch_name=$3 AND base_branch IS NOT DISTINCT FROM $4 AND worktree_path IS NOT DISTINCT FROM $5",
                &[&row.id, &gate.local, &merge.branch, &merge.base, &merge.path],
            )
            .await?;
        Ok(if updated == 0 {
            failure("Failed to mark worktree as merged")
        } else {
            json!({})
        })
    })
    .await
    .map_err(DomainError::internal)
}

async fn update(
    tx: &Transaction<'_>,
    gate: &Gate,
    action: Action,
    may_write: bool,
    reference: &str,
    arguments: &Value,
) -> Result<Step, TransactionError> {
    if let Some(refusal) = gate.machine(tx).await? {
        return Ok(Step::Done(refusal));
    }
    let resolved = resolve(tx, gate, Kind::Worktree, reference).await?;
    if let Err(Refusal::Gate(refusal)) = resolved {
        return Ok(Step::Done(refusal));
    }
    // Python checks the caller's definition before it resolves the reference.
    if matches!(action, Action::SetNote) && !may_write {
        return Ok(Step::Done(failure(format!(
            "Caller's definition must grant {NOTE_CAPABILITY}"
        ))));
    }
    let row = match resolved {
        Ok(row) => row,
        Err(refusal) => return Ok(Step::Done(refusal.into_value())),
    };
    let id = row.id;
    let done = |updated: u64, refusal: &str| {
        Step::Done(if updated == 0 {
            failure(refusal)
        } else {
            json!({})
        })
    };
    Ok(match action {
        Action::Abandon => done(
            tx.execute(
                "UPDATE worktrees SET status='abandoned',updated_at=now() WHERE id=$1 AND machine_id=$2 AND status IS DISTINCT FROM 'deleting'",
                &[&id, &gate.local],
            )
            .await?,
            "Failed to abandon worktree",
        ),
        Action::Reactivate => done(
            tx.execute(
                "UPDATE worktrees SET status='active',merged_at=NULL,cleanup_after=NULL,updated_at=now() WHERE id=$1 AND machine_id=$2 AND status IS DISTINCT FROM 'deleting'",
                &[&id, &gate.local],
            )
            .await?,
            "Failed to reactivate worktree",
        ),
        Action::MarkMerged => {
            let Some(branch) = row.branch else {
                return Ok(Step::Done(failure(format!(
                    "Detached worktree '{id}' cannot be marked as merged"
                ))));
            };
            let detail = tx
                .query_one(
                    "SELECT w.base_branch,w.worktree_path,p.root_path FROM worktrees w LEFT JOIN project_checkouts p ON p.machine_id=$2 AND p.project_id=w.project_id WHERE w.id=$1",
                    &[&id, &gate.local],
                )
                .await?;
            Step::Merge(Merge {
                id,
                branch,
                base: detail.try_get(0)?,
                path: detail.try_get(1)?,
                repo: detail
                    .try_get::<_, Option<String>>(2)?
                    .map(PathBuf::from),
            })
        }
        Action::SetNote => Step::Done(write_note(tx, id, arguments).await?),
    })
}

/// Whether Git shows the branch merged into its base, or `None` with no project checkout on
/// this machine, where Python has no Git manager.
async fn git_merged(merge: &Merge) -> Option<bool> {
    let repo = merge.repo.as_ref()?;
    let path = merge.path.as_ref().map(PathBuf::from);
    let cwd = match &path {
        Some(path) if tokio::fs::try_exists(path).await.unwrap_or(false) => path,
        _ => repo,
    };
    Some(match Checkout::open(cwd).await {
        Ok(checkout) => checkout
            .is_ancestor(
                &qualified(&merge.branch),
                &qualified(merge.base.as_deref().unwrap_or_default()),
            )
            .await
            .unwrap_or(false),
        Err(_) => false,
    })
}

/// Python's `_caller_may_write_notes`: a session on this machine whose enabled definition
/// holds the note capability.
async fn may_write_notes(
    pool: &Pool,
    session: Option<Uuid>,
    local: Uuid,
) -> Result<bool, DomainError> {
    let Some(session) = session else {
        return Ok(false);
    };
    let row = pool
        .get()
        .await
        .map_err(DomainError::internal)?
        .query_opt(
            "SELECT s.machine_id,s.project_id,CASE WHEN jsonb_typeof(v.variables->'_agent_type')='string' THEN NULLIF(v.variables->>'_agent_type','') END FROM sessions s LEFT JOIN session_variables v ON v.session_id=s.id WHERE s.id=$1",
            &[&session],
        )
        .await
        .map_err(DomainError::internal)?;
    let Some(row) = row else {
        return Ok(false);
    };
    let machine: Option<Uuid> = row.try_get(0).map_err(DomainError::internal)?;
    let project: Option<Uuid> = row.try_get(1).map_err(DomainError::internal)?;
    let role: Option<String> = row.try_get(2).map_err(DomainError::internal)?;
    let (Some(project), Some(role)) = (project, role) else {
        return Ok(false);
    };
    if machine != Some(local) {
        return Ok(false);
    }
    let body = match enabled_definition(pool, &role, project).await {
        Ok(body) => body,
        Err(DefinitionUnread::Invalid) => None,
        Err(error) => return Err(DomainError::internal(error)),
    };
    Ok(body.is_some_and(|body| {
        let held: Vec<String> = body.normalized()["capabilities"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        holds_capability(&held, NOTE_CAPABILITY)
    }))
}

fn text_problem(name: &str, value: &str, required: bool) -> Option<String> {
    if required && value.trim().is_empty() {
        return Some(format!("{name} must not be blank"));
    }
    if value.contains(['\n', '\r']) {
        return Some(format!("{name} must be a single line"));
    }
    None
}

async fn write_note(
    tx: &Transaction<'_>,
    id: Uuid,
    arguments: &Value,
) -> Result<Value, TransactionError> {
    let text = |key: &str| arguments[key].as_str().unwrap_or_default();
    let (owner, next_action, blocker) = (text("owner"), text("next_action"), text("blocker"));
    let eta = arguments["eta"].as_str();
    let problem = text_problem("owner", owner, true)
        .or_else(|| text_problem("next_action", next_action, true))
        .or_else(|| text_problem("blocker", blocker, false))
        .or_else(|| eta.and_then(|eta| text_problem("eta", eta, false)));
    if let Some(problem) = problem {
        return Ok(failure(problem));
    }
    let written_at = Utc::now().trunc_subsecs(6);
    let eta = eta.map(str::trim).filter(|eta| !eta.is_empty());
    tx.execute(
        "INSERT INTO worktree_notes(worktree_id,owner,next_action,blocker,updated_at,eta) VALUES ($1,$2,$3,$4,$5,$6) \
         ON CONFLICT (worktree_id) DO UPDATE SET owner=EXCLUDED.owner,next_action=EXCLUDED.next_action,blocker=EXCLUDED.blocker,updated_at=EXCLUDED.updated_at,eta=EXCLUDED.eta",
        &[&id, &owner.trim(), &next_action.trim(), &blocker.trim(), &written_at, &eta],
    )
    .await?;
    Ok(json!({"updated_at": isoformat(written_at)}))
}

/// Python's `datetime.isoformat()` for a UTC time: microseconds only when nonzero.
fn isoformat(time: DateTime<Utc>) -> String {
    if time.timestamp_subsec_micros() == 0 {
        time.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        time.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
    }
}
