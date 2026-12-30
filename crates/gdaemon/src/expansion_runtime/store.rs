use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_plans::expansion_runs::{self, ExpansionRun};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::expansion_compile::{AdmittedPlan, PLAN_CHECKOUT_OPTION, REPOSITORY_CHECKOUT_OPTION};

use super::StartExpansion;

pub(super) async fn task_project(
    tx: &Transaction<'_>,
    caller: Uuid,
    task: Uuid,
    lock: bool,
) -> Result<Option<Uuid>, TransactionError> {
    let sql = if lock {
        "SELECT t.project_id FROM tasks t JOIN sessions s ON s.project_id = t.project_id
         WHERE t.id = $1 AND s.id = $2 FOR NO KEY UPDATE OF t"
    } else {
        "SELECT t.project_id FROM tasks t JOIN sessions s ON s.project_id = t.project_id
         WHERE t.id = $1 AND s.id = $2"
    };
    let row = tx.query_opt(sql, &[&task, &caller]).await?;
    Ok(row.as_ref().map(|row| row.try_get(0)).transpose()?)
}

pub(super) async fn admitted_run(
    tx: &Transaction<'_>,
    caller: Uuid,
    id: Uuid,
    lock: bool,
) -> Result<Option<ExpansionRun>, TransactionError> {
    let sql = if lock {
        "SELECT r.* FROM expansion_runs r JOIN sessions s ON s.project_id = r.project_id
         WHERE r.id = $1 AND s.id = $2 FOR UPDATE OF r"
    } else {
        "SELECT r.* FROM expansion_runs r JOIN sessions s ON s.project_id = r.project_id
         WHERE r.id = $1 AND s.id = $2"
    };
    tx.query_opt_as(sql, &[&id, &caller]).await
}

pub(super) async fn active_run(
    tx: &Transaction<'_>,
    project: Uuid,
    parent: Uuid,
) -> Result<Option<ExpansionRun>, TransactionError> {
    tx.query_opt_as(
        "SELECT * FROM expansion_runs WHERE parent_task_id = $1 AND project_id = $2
           AND status IN ('pending', 'running', 'compiled', 'applying')
         ORDER BY created_at DESC, id DESC LIMIT 1",
        &[&parent, &project],
    )
    .await
}

pub(super) async fn create(
    tx: &Transaction<'_>,
    project: Uuid,
    caller: Uuid,
    request: &StartExpansion,
    admitted: Option<&AdmittedPlan>,
    repository: Option<&Value>,
) -> Result<ExpansionRun, TransactionError> {
    let id = Uuid::new_v4();
    let plan = admitted.map(|plan| plan.path.as_str());
    let source = if plan.is_some() { "plan" } else { "task" };
    let mut options = json!({"auto_apply": request.auto_apply});
    if let Some(admitted) = admitted {
        options[PLAN_CHECKOUT_OPTION] = admitted.checkout.clone();
    } else if let Some(repository) = repository {
        options[REPOSITORY_CHECKOUT_OPTION] = repository.clone();
    }
    tx.query_opt_as(
        "INSERT INTO expansion_runs (id, parent_task_id, project_id, triggering_session_id,
                                     input_source, plan_file, options_json, provider, model)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING *",
        &[
            &id,
            &request.parent_task_id,
            &project,
            &caller,
            &source,
            &plan,
            &options,
            &request.provider,
            &request.model,
        ],
    )
    .await?
    .ok_or(TransactionError::Aborted)
}

pub(super) async fn subscribe(
    tx: &Transaction<'_>,
    run: &ExpansionRun,
    caller: Uuid,
) -> Result<Vec<Uuid>, TransactionError> {
    // UNION also terminates if legacy session data contains a parent cycle.
    let rows = tx
        .query(
            "WITH RECURSIVE lineage(id, parent_session_id) AS (
             SELECT id, parent_session_id FROM sessions WHERE id = $2 AND project_id = $3
             UNION
             SELECT s.id, s.parent_session_id FROM sessions s
             JOIN lineage ON s.id = lineage.parent_session_id WHERE s.project_id = $3
         )
         INSERT INTO completion_subscribers (completion_id, session_id)
         SELECT $1, id FROM lineage ORDER BY id
         ON CONFLICT (completion_id, session_id) DO NOTHING RETURNING session_id",
            &[&run.id, &caller, &run.project_id],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?)
}

pub(super) async fn read(pool: &Pool, id: Uuid) -> Result<Option<ExpansionRun>, TransactionError> {
    pool.transaction(None, async |tx| expansion_runs::get(tx, id).await)
        .await
}

pub(super) fn has_prepare(run: &ExpansionRun) -> bool {
    run.checkpoints
        .as_ref()
        .and_then(|data| data.get("compile_prepare"))
        .is_some()
}
