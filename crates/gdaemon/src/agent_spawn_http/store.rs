use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::mutate::SessionLock;
use gobby_sessions::register::{
    Registration, WebChatRegistration, register_session_in, register_web_chat_in,
};
use gobby_tasks::detail::load_task;
use gobby_tasks::write::claims::record_successful_claim;
use gobby_templates::{Definition, agent_model::builtin_default, resolve_definition};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::{Failure, Input, RouteContext};
use crate::front_door::sessions::current_chat_policy;

#[derive(Deserialize)]
pub(super) struct Task {
    pub id: Uuid,
    #[serde(rename = "project_id")]
    pub project: Uuid,
    #[serde(rename = "seq_num")]
    sequence: Option<i32>,
    title: String,
    description: Option<String>,
    #[serde(rename = "validation_criteria")]
    criteria: Option<String>,
    state: TaskState,
}

#[derive(Deserialize)]
struct TaskState {
    name: String,
    is_closed: bool,
    is_escalated: bool,
}

fn reference(id: Uuid, sequence: Option<i32>) -> String {
    sequence
        .filter(|sequence| *sequence != 0)
        .map_or_else(|| id.to_string(), |sequence| format!("#{sequence}"))
}

pub(super) async fn task(pool: &Pool, task_ref: &str) -> Result<Option<Task>, Failure> {
    let db = pool.get().await.map_err(|_| Failure::internal())?;
    read_task(&db, task_ref).await
}

async fn read_task(db: &tokio_postgres::Client, task_ref: &str) -> Result<Option<Task>, Failure> {
    load_task(db, task_ref)
        .await?
        .map(|fields| {
            serde_json::from_value(Value::Object(fields)).map_err(|_| Failure::internal())
        })
        .transpose()
}

pub(super) async fn prompt(pool: &Pool, task: &Task) -> String {
    let mut text = format!(
        "## Task {}: {}",
        reference(task.id, task.sequence),
        task.title
    );
    if let Some(description) = task
        .description
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        text.push_str("\n\n");
        text.push_str(description);
    }
    if let Some(criteria) = task.criteria.as_deref().filter(|value| !value.is_empty()) {
        text.push_str("\n\n### Validation Criteria\n");
        text.push_str(criteria);
    }
    if let Ok(db) = pool.get().await
        && let Ok(rows) = db
            .query(
                "SELECT depends_on::text FROM task_dependencies WHERE task_id = $1 ORDER BY id",
                &[&task.id],
            )
            .await
    {
        let mut lines = String::new();
        for row in rows {
            let id: &str = row.get(0);
            if let Ok(Some(dependency)) = read_task(&db, id).await {
                let reference = reference(dependency.id, dependency.sequence);
                lines.push_str(&format!(
                    "\n- {reference}: {} ({})",
                    dependency.title, dependency.state.name
                ));
            }
        }
        if !lines.is_empty() {
            text.push_str("\n\n### Dependencies");
            text.push_str(&lines);
        }
    }
    text.push_str("\n\n---\nWork on this task. When done, validate and close it. If blocked, escalate with a clear explanation.");
    text
}

pub(super) async fn preamble(
    pool: &Pool,
    agent: &str,
    project: Option<Uuid>,
) -> Result<Option<String>, Failure> {
    pool.read_snapshot(async |tx| {
        let definition = match resolve_definition(tx, agent, project).await {
            Ok(Definition::Found(definition)) if definition.enabled || project.is_none() => {
                definition
            }
            Ok(Definition::Missing | Definition::Invalid) if agent == "default" => {
                let body = builtin_default();
                return Ok(body["prompts"]["agent"].as_str().map(str::to_owned));
            }
            _ if project.is_none() => return Ok(None),
            _ => {
                return Err(Failure::bad(format!(
                    "Agent '{agent}' was not found or is disabled"
                )));
            }
        };
        let body = definition.body.normalized();
        if body["surfaces"]
            .as_array()
            .is_some_and(|surfaces| !surfaces.iter().any(|surface| surface == "spawn"))
        {
            return Err(Failure::bad(format!(
                "Agent '{agent}' does not support the 'spawn' surface"
            )));
        }
        Ok(body["prompts"]["agent"].as_str().map(str::to_owned))
    })
    .await
}

pub(super) fn local_machine(ctx: &RouteContext<'_>) -> Result<Uuid, Failure> {
    read_machine_id_from_home(ctx.family.home())
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(Failure::internal)
}

pub(super) async fn register(
    tx: &Transaction<'_>,
    external_id: &str,
    source: &str,
    project_id: Uuid,
    machine_id: Uuid,
) -> Result<Uuid, Failure> {
    register_session_in(
        tx,
        &Registration {
            external_id,
            source,
            machine_id,
            project_id,
            transcript_path: None,
            git_branch: None,
            parent_session_id: None,
            agent_run_id: None,
            agent_depth: 0,
            sandbox_enabled: None,
            sandbox_policy_hash: None,
        },
    )
    .await
    .map(|session| session.id)
    .map_err(|_| Failure::internal())
}

pub(super) async fn web_chat(
    ctx: &RouteContext<'_>,
    task: &Task,
    input: Input,
) -> Result<Value, Failure> {
    let source = input
        .args
        .provider
        .as_deref()
        .filter(|source| !source.is_empty())
        .unwrap_or("claude");
    let model = input.args.model.as_deref();
    let machine = local_machine(ctx)?;
    let is_local = [Some(source), model]
        .into_iter()
        .flatten()
        .any(|value| value.trim().to_ascii_lowercase().starts_with("endpoint:"));
    let policy_hash = current_chat_policy(ctx.family.subscribe_config())();
    let sequence = SessionLock::Sequence(task.project);
    let session = ctx
        .pool
        .fenced_transaction(Some(&sequence), async |tx| {
            ctx.lease()?;
            // Terminal registration may already hold the machine row while waiting for this
            // project's sequence. Refuse contention rather than holding the locks in reverse order.
            let machine_owner = tx
                .query_opt(
                    "SELECT m.owner_user_id FROM machines m JOIN projects p ON p.id = $2
             WHERE m.id = $1 AND p.deleted_at IS NULL FOR SHARE OF m, p NOWAIT",
                    &[&machine, &task.project],
                )
                .await
                .map_err(|error| match error {
                    TransactionError::Server(error)
                        if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) =>
                    {
                        Failure::detail(
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            "Local machine or project is busy",
                        )
                    }
                    error => error.into(),
                })?
                .map(|row| row.try_get::<_, Option<Uuid>>(0))
                .transpose()?
                .flatten();
            if !machine_owner.is_some_and(|owner| ctx.owns_machine(owner)) {
                return Err(Failure::bad(
                    "Local machine or project is unavailable to this caller",
                ));
            }
            let session = register_web_chat_in(
                tx,
                WebChatRegistration {
                    machine_id: machine,
                    project_id: task.project,
                    source,
                    model,
                    is_local,
                    sandbox_policy_hash: &policy_hash,
                },
            )
            .await?;
            ctx.lease()?;
            Ok::<_, Failure>(session)
        })
        .await?;
    if input.args.claim && !task.state.is_closed && !task.state.is_escalated {
        let claimed = claim_web_chat(ctx, task, session)
            .await
            .map_err(|mut failure| {
                failure.body["conversation_id"] = json!(session);
                failure
            })?;
        if claimed {
            ctx.task_updated(&input.task_ref).await;
        }
    }
    Ok(
        json!({"success": true, "claim": input.args.claim, "conversation_id": session, "prompt": input.args.prompt}),
    )
}

async fn claim_web_chat(
    ctx: &RouteContext<'_>,
    task: &Task,
    session: Uuid,
) -> Result<bool, Failure> {
    ctx.pool
        .fenced_transaction(None, async |tx| {
            let row = tx
                .query_opt(
                    "SELECT 1 FROM tasks WHERE id = $1 AND project_id = $2 AND closed_at IS NULL
             AND escalated_at IS NULL AND is_escalated IS NOT TRUE
             AND claimed_by_session_id IS NULL FOR UPDATE",
                    &[&task.id, &task.project],
                )
                .await?;
            ctx.lease()?;
            if row.is_none() {
                return Ok(false);
            }
            tx.execute(
                "UPDATE tasks SET claimed_by_session_id = $2, updated_at = now() WHERE id = $1",
                &[&task.id, &session],
            )
            .await?;
            record_successful_claim(tx, &task.id.to_string(), session, None, false)
                .await
                .map_err(|_| Failure::internal())?;
            ctx.lease()?;
            Ok(true)
        })
        .await
}
