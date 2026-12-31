//! The dormant `gobby-tasks-ops` annotation writes (`tasks/_affected_files.py:186-241`,
//! `tasks/_artifacts.py:104-290`).
//!
//! Each tool resolves the task as Python does (`#N` and paths in the caller's project, a UUID
//! in any project) and gives that connection back, then writes in one transaction whose first
//! step is Python's claim authority rule. A `manage_task_claims` grant counts only in the
//! caller's own project.

mod descriptors;

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use self::descriptors::*;
use super::{
    Arguments, Fragment, OPS_DESCRIPTION, OPS_SERVER, Slot, pool_failure, raised, recorded, scope,
    tool, write_failure,
};
use crate::write::WriteError;
use crate::write::annotations::{
    ClaimedWrite, ClaimedWriteError, DeclaredSource, IsolationFamily, append_section_claimed,
    clear_isolation_claimed, set_affected_files_claimed, set_artifacts_claimed,
};
use crate::write::claims::ClaimAuthorityRefusal;

recorded!(SetAffectedFiles, SET_AFFECTED_FILES_SCHEMA);
recorded!(SetArtifact, SET_ARTIFACT_SCHEMA);
recorded!(SetArtifactsAtomic, SET_ARTIFACTS_ATOMIC_SCHEMA);
recorded!(ClearIsolationPair, CLEAR_ISOLATION_PAIR_SCHEMA);
recorded!(AppendDescriptionSection, APPEND_DESCRIPTION_SECTION_SCHEMA);

/// `SANCTIONED_PATH` (`mcp_proxy/tools/tasks/_authorization.py:25-27`).
const SANCTIONED_PATH: &str =
    "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.";

/// The writes at their listing places: each ahead of the reads of its Python registry.
pub(super) fn fragments(pool: Arc<Pool>, current_machine: Uuid) -> Vec<Fragment> {
    vec![
        Fragment {
            slot: Slot::OpsAffectedFilesWrite,
            family: Box::new(Writes {
                pool: Arc::clone(&pool),
                current_machine,
                build: affected_files,
            }),
        },
        Fragment {
            slot: Slot::OpsArtifactsWrite,
            family: Box::new(Writes {
                pool,
                current_machine,
                build: artifacts,
            }),
        },
    ]
}

struct Writes {
    pool: Arc<Pool>,
    current_machine: Uuid,
    build: fn(&Arc<Pool>, Uuid) -> Vec<ToolDefinition>,
}

impl ToolFamily for Writes {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            OPS_SERVER,
            OPS_DESCRIPTION,
            (self.build)(&self.pool, self.current_machine),
        )
    }
}

fn affected_files(pool: &Arc<Pool>, machine: Uuid) -> Vec<ToolDefinition> {
    vec![tool::<SetAffectedFiles, _, _>(
        pool,
        "set_affected_files",
        SET_AFFECTED_FILES_DESCRIPTION,
        SET_AFFECTED_FILES_BRIEF,
        move |pool, context, arguments| set_affected_files(pool, machine, context, arguments),
    )]
}

fn artifacts(pool: &Arc<Pool>, machine: Uuid) -> Vec<ToolDefinition> {
    vec![
        tool::<SetArtifact, _, _>(
            pool,
            "set_artifact",
            SET_ARTIFACT_DESCRIPTION,
            SET_ARTIFACT_BRIEF,
            move |pool, context, arguments| set_artifact(pool, machine, context, arguments),
        ),
        tool::<SetArtifactsAtomic, _, _>(
            pool,
            "set_artifacts_atomic",
            SET_ARTIFACTS_ATOMIC_DESCRIPTION,
            SET_ARTIFACTS_ATOMIC_BRIEF,
            move |pool, context, arguments| set_artifacts_atomic(pool, machine, context, arguments),
        ),
        tool::<ClearIsolationPair, _, _>(
            pool,
            "clear_isolation_pair",
            CLEAR_ISOLATION_PAIR_DESCRIPTION,
            CLEAR_ISOLATION_PAIR_BRIEF,
            move |pool, context, arguments| clear_isolation_pair(pool, machine, context, arguments),
        ),
        tool::<AppendDescriptionSection, _, _>(
            pool,
            "append_description_section",
            APPEND_DESCRIPTION_SECTION_DESCRIPTION,
            APPEND_DESCRIPTION_SECTION_BRIEF,
            move |pool, context, arguments| append_section(pool, machine, context, arguments),
        ),
    ]
}

async fn set_affected_files(
    pool: Arc<Pool>,
    machine: Uuid,
    context: ToolContext,
    arguments: Arguments<SetAffectedFiles>,
) -> Result<Value, ToolError> {
    let target = match target(&pool, machine, &context, arguments.str("task_id")).await? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let files: Vec<String> = arguments
        .strings("files")
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let source = match arguments.str("source") {
        Some("expansion") => DeclaredSource::Expansion,
        Some("observed") => DeclaredSource::Observed,
        _ => DeclaredSource::Manual,
    };
    match set_affected_files_claimed(&pool, &target.write, &files, source).await {
        Ok(stored) => Ok(json!({
            "task_id": target.id,
            "files_set": stored.len(),
            "files": stored,
        })),
        Err(error) => refused(
            "set_affected_files",
            &target,
            error,
            "invalid_affected_files",
        ),
    }
}

async fn set_artifact(
    pool: Arc<Pool>,
    machine: Uuid,
    context: ToolContext,
    arguments: Arguments<SetArtifact>,
) -> Result<Value, ToolError> {
    let target = match target(&pool, machine, &context, arguments.str("task_id")).await? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let field = arguments.str("field").unwrap_or_default().to_owned();
    let value = arguments.value("value").cloned().unwrap_or(Value::Null);
    let fields = Map::from_iter([(field, value)]);
    let written = set_artifacts_claimed(&pool, &target.write, &fields).await;
    artifacts_answer("set_artifact", &target, written)
}

async fn set_artifacts_atomic(
    pool: Arc<Pool>,
    machine: Uuid,
    context: ToolContext,
    arguments: Arguments<SetArtifactsAtomic>,
) -> Result<Value, ToolError> {
    let target = match target(&pool, machine, &context, arguments.str("task_id")).await? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let fields = arguments
        .value("fields")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let written = set_artifacts_claimed(&pool, &target.write, &fields).await;
    artifacts_answer("set_artifacts_atomic", &target, written)
}

async fn clear_isolation_pair(
    pool: Arc<Pool>,
    machine: Uuid,
    context: ToolContext,
    arguments: Arguments<ClearIsolationPair>,
) -> Result<Value, ToolError> {
    let target = match target(&pool, machine, &context, arguments.str("task_id")).await? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let family = match arguments.str("family") {
        Some("clone") => IsolationFamily::Clone,
        _ => IsolationFamily::Worktree,
    };
    let written = clear_isolation_claimed(&pool, &target.write, family).await;
    artifacts_answer("clear_isolation_pair", &target, written)
}

async fn append_section(
    pool: Arc<Pool>,
    machine: Uuid,
    context: ToolContext,
    arguments: Arguments<AppendDescriptionSection>,
) -> Result<Value, ToolError> {
    let target = match target(&pool, machine, &context, arguments.str("task_id")).await? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let heading = arguments.str("heading").unwrap_or_default();
    let body = arguments.str("body").unwrap_or_default();
    match append_section_claimed(&pool, &target.write, heading, body).await {
        Ok(appended) => Ok(json!({"ok": true, "task_id": target.id, "appended": appended})),
        Err(error) => refused(
            "append_description_section",
            &target,
            error,
            "invalid_description_section",
        ),
    }
}

/// The resolved task a write names, with Python's `#N` for its refusals.
struct Target {
    write: ClaimedWrite,
    id: String,
    task_ref: String,
    reference: String,
}

/// The caller's project and session. A verified operator without a session (an API key or an
/// unconfined browser) writes in the call's project; an unverified or daemon-owned call has
/// no provenance and is raised.
fn writer(context: &ToolContext) -> Result<(&str, Option<&str>), ToolError> {
    match &context.caller {
        Some(
            ToolCaller::Session {
                session_id,
                project_id,
                ..
            }
            | ToolCaller::Agent {
                session_id,
                project_id,
                ..
            },
        ) => Ok((project_id, Some(session_id))),
        Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }) => {
            scope::context_project(context)
                .map(|project| (project, None))
                .ok_or_else(|| raised("A task annotation write without a session needs a project"))
        }
        Some(ToolCaller::DaemonOwned { .. }) | None => {
            Err(raised("A task annotation write needs a verified caller"))
        }
    }
}

/// Resolve `reference` as Python does (a UUID in any project) on a connection given back
/// before the write. A refusal is the tool's answer.
async fn target(
    pool: &Pool,
    current_machine: Uuid,
    context: &ToolContext,
    reference: Option<&str>,
) -> Result<Result<Target, Value>, ToolError> {
    let reference = reference.unwrap_or_default();
    let context = &scope::with_task_project(pool, context.clone(), reference).await?;
    let (project, caller) = writer(context)?;
    let project_id = Uuid::parse_str(project).map_err(raised)?;
    let caller = caller.map(Uuid::parse_str).transpose().map_err(raised)?;
    let client = pool.get().await.map_err(pool_failure)?;
    let id = match scope::task_id(&client, context, reference, Some(project)).await? {
        Ok(id) => id,
        Err(error) => return Ok(Err(json!({"error": format!("Invalid task_id: {error}")}))),
    };
    let task_id = Uuid::parse_str(&id).map_err(raised)?;
    let row = client
        .query_opt("SELECT seq_num FROM tasks WHERE id = $1", &[&task_id])
        .await
        .map_err(raised)?;
    let Some(row) = row else {
        return Ok(Err(not_found(reference)));
    };
    let seq: Option<i32> = row.try_get(0).map_err(raised)?;
    Ok(Ok(Target {
        write: ClaimedWrite {
            project_id,
            task_id,
            caller,
            current_machine,
        },
        task_ref: seq.map_or_else(|| id.clone(), |seq| format!("#{seq}")),
        id,
        reference: reference.to_owned(),
    }))
}

fn not_found(reference: &str) -> Value {
    json!({"error": format!("Invalid task_id: Task {reference} not found")})
}

fn artifacts_answer(
    action: &str,
    target: &Target,
    written: Result<Map<String, Value>, ClaimedWriteError>,
) -> Result<Value, ToolError> {
    match written {
        Ok(artifacts) => Ok(json!({"ok": true, "task_id": target.id, "artifacts": artifacts})),
        Err(error) => refused(action, target, error, "invalid_artifact_value"),
    }
}

/// A write that wrote nothing, answered as Python answers it: claim refusals as
/// `task_error`, artifact rules and invalid values as `{"ok": false, ...}`.
fn refused(
    action: &str,
    target: &Target,
    error: ClaimedWriteError,
    invalid: &str,
) -> Result<Value, ToolError> {
    let task_ref = &target.task_ref;
    match error {
        ClaimedWriteError::Refused(ClaimAuthorityRefusal::SessionRequired { owner }) => Ok(json!({
            "success": false,
            "status": "error",
            "error": format!(
                "Cannot {action}: task {task_ref} is claimed by session '{owner}' and no \
                 session context is available."
            ),
            "error_code": "SESSION_REQUIRED",
            "claimed_by": owner.to_string(),
        })),
        ClaimedWriteError::Refused(ClaimAuthorityRefusal::ClaimedByOther { owner }) => Ok(json!({
            "success": false,
            "status": "error",
            "error": format!("Cannot {action}: task {task_ref} is claimed by session '{owner}'."),
            "error_code": "TASK_CLAIM_CONFLICT",
            "claimed_by": owner.to_string(),
            "message": SANCTIONED_PATH,
        })),
        ClaimedWriteError::Write(WriteError::ArtifactConstraint { predicate, message }) => {
            Ok(json!({
                "ok": false,
                "error": "artifact_constraint",
                "predicate": predicate,
                "message": message,
            }))
        }
        ClaimedWriteError::Write(WriteError::Invalid(message)) => {
            Ok(json!({"ok": false, "error": invalid, "message": message}))
        }
        ClaimedWriteError::Write(WriteError::NotFound(_)) => Ok(not_found(&target.reference)),
        ClaimedWriteError::Write(error) => Err(write_failure(error)),
    }
}
