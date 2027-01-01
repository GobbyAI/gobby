use gobby_core::postgres_pool::{FromRow, Pool, RowError, Transaction, TransactionError};
use gobby_plans::expansion_runs::{self, ExpansionRun};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::expansion_compile::{AdmittedPlan, PLAN_CHECKOUT_OPTION, REPOSITORY_CHECKOUT_OPTION};

use super::StartExpansion;

/// A run with the version of the row it was read from. Equal versions prove the same write.
pub(super) struct VersionedRun {
    pub(super) run: ExpansionRun,
    pub(super) version: String,
}

impl FromRow for VersionedRun {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        Ok(Self {
            run: ExpansionRun::from_row(row)?,
            version: row.try_get("row_version")?,
        })
    }
}

pub(super) async fn task_project(
    tx: &Transaction<'_>,
    task: Uuid,
    lock: bool,
) -> Result<Option<Uuid>, TransactionError> {
    let sql = if lock {
        "SELECT project_id FROM tasks WHERE id = $1 FOR NO KEY UPDATE"
    } else {
        "SELECT project_id FROM tasks WHERE id = $1"
    };
    let row = tx.query_opt(sql, &[&task]).await?;
    Ok(row.as_ref().map(|row| row.try_get(0)).transpose()?)
}

pub(super) async fn locked_run(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<Option<ExpansionRun>, TransactionError> {
    tx.query_opt_as(
        "SELECT * FROM expansion_runs WHERE id = $1 FOR UPDATE",
        &[&id],
    )
    .await
}

/// Puts a failed run back to where its worker continues: a run that has a spec applies it
/// again without another model call, any other compiles from the start.
pub(super) async fn retry(
    tx: &Transaction<'_>,
    run: &ExpansionRun,
) -> Result<ExpansionRun, TransactionError> {
    let status = if run.compiled_spec.is_some() {
        "compiled"
    } else {
        "running"
    };
    tx.query_opt_as(
        "UPDATE expansion_runs SET status = $2, error = NULL, completed_at = NULL,
                updated_at = NOW() WHERE id = $1 RETURNING *",
        &[&run.id, &status],
    )
    .await?
    .ok_or(TransactionError::Aborted)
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
             SELECT id, parent_session_id FROM sessions WHERE id = $2
             UNION
             SELECT s.id, s.parent_session_id FROM sessions s
             JOIN lineage ON s.id = lineage.parent_session_id
         )
         INSERT INTO completion_subscribers (completion_id, session_id)
         SELECT $1, id FROM lineage ORDER BY id
         ON CONFLICT (completion_id, session_id) DO NOTHING RETURNING session_id",
            &[&run.id, &caller],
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

pub(super) async fn read_versioned(
    pool: &Pool,
    id: Uuid,
) -> Result<Option<VersionedRun>, TransactionError> {
    pool.transaction(None, async |tx| {
        tx.query_opt_as(
            "SELECT *, xmin::text AS row_version FROM expansion_runs WHERE id = $1",
            &[&id],
        )
        .await
    })
    .await
}

pub(super) fn has_prepare(run: &ExpansionRun) -> bool {
    run.checkpoints
        .as_ref()
        .and_then(|data| data.get("compile_prepare"))
        .is_some()
}
