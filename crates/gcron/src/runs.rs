use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction};
use tokio::sync::watch;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, GenericClient, Row};
use uuid::Uuid;

use crate::jobs::{Page, PageRequest, storage_error};
use crate::model::{ChildType, CronRun, CronRunChild};
use crate::output_files::{OutputFiles, remove_outputs};
use crate::write::write;

mod pipelines;
pub use pipelines::PipelineOccurrence;

const COUNT_RUNNING: &str = "SELECT COUNT(*) FROM cron_runs
                 WHERE machine_id = $1 AND status IN ('pending', 'running')";

const SCOPED_HISTORY: &str = "SELECT r.*, p.status AS pipeline_status, a.status AS agent_status
    FROM cron_runs AS r JOIN cron_jobs AS j ON j.id = r.cron_job_id
    LEFT JOIN pipeline_executions AS p ON p.id = r.pipeline_execution_id AND p.project_id = j.project_id
    LEFT JOIN agent_runs AS a ON a.id = r.agent_run_id AND EXISTS (
        SELECT 1 FROM sessions s WHERE s.id = a.parent_session_id AND s.project_id = j.project_id
    )
    WHERE ($1::uuid IS NULL OR j.project_id = $1)";

pub(crate) struct StoredOutput {
    pub active_shell: bool,
    pub bytes_seen: Option<i64>,
    pub truncated: Option<bool>,
    pub reference: Option<String>,
}

/// The runs one write deletes at most, so that it fits its time limit however long the history is.
const HISTORY_PAGE: i64 = 500;

/// Deletes the runs that `condition` names with `$1`, page by page, the oldest first. No page is
/// started once `stop` is set; false means that it ended the deletion.
pub(crate) async fn delete_history(
    db: &Pool,
    files: Option<&OutputFiles>,
    condition: &str,
    parameter: &(dyn ToSql + Sync),
    stop: Option<&watch::Sender<bool>>,
) -> Result<bool, DomainError> {
    let page = format!(
        "SELECT id FROM cron_runs WHERE {condition}
          ORDER BY created_at, id LIMIT $2 FOR UPDATE"
    );
    while !stop.is_some_and(|stop| *stop.borrow()) {
        let deleted = write(db, async |tx| {
            let ids = tx
                .query(&page, &[parameter, &HISTORY_PAGE])
                .await
                .map_err(storage_error)?
                .into_iter()
                .map(|row| row.try_get(0).map_err(storage_error))
                .collect::<Result<Vec<Uuid>, _>>()?;
            if !ids.is_empty() {
                tx.execute("DELETE FROM cron_runs WHERE id = ANY($1::uuid[])", &[&ids])
                    .await
                    .map_err(storage_error)?;
            }
            Ok(ids)
        })
        .await?;
        if deleted.is_empty() {
            return Ok(true);
        }
        if let Some(files) = files {
            remove_outputs(files, deleted).await;
        }
    }
    Ok(false)
}

pub struct Runs;

impl Runs {
    pub(crate) async fn stored_output(
        db: &Client,
        project: Uuid,
        run: Uuid,
    ) -> Result<Option<StoredOutput>, DomainError> {
        db.query_opt(
            "SELECT j.action_type = 'shell' AND r.status IN ('pending', 'running'),
                    r.output_bytes_seen, r.output_truncated, r.output_raw_ref
             FROM cron_runs r JOIN cron_jobs j ON j.id = r.cron_job_id
             WHERE j.project_id = $1 AND r.id = $2",
            &[&project, &run],
        )
        .await
        .map_err(storage_error)?
        .map(|row| {
            Ok(StoredOutput {
                active_shell: row.try_get(0).map_err(storage_error)?,
                bytes_seen: row.try_get(1).map_err(storage_error)?,
                truncated: row.try_get(2).map_err(storage_error)?,
                reference: row.try_get(3).map_err(storage_error)?,
            })
        })
        .transpose()
    }
    pub async fn fail_dispatched_pipeline(
        db: &Pool,
        project_id: Uuid,
        run_id: Uuid,
        claim: &CronRun,
        execution_id: Uuid,
        error: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, DomainError> {
        let machine_id = Uuid::parse_str(&claim.machine_id).map_err(DomainError::internal)?;
        write(db, async |tx| {
            let changed = tx
                .execute(
                    "UPDATE cron_runs r SET status = 'failed', completed_at = $6, error = $5
               FROM cron_jobs j, pipeline_executions p
              WHERE r.id = $1 AND r.scheduler_owner = $2 AND r.pipeline_execution_id = $3
                AND r.status = 'dispatched' AND j.id = r.cron_job_id AND j.project_id = $4
                AND j.action_type = 'pipeline' AND r.agent_run_id IS NULL
                AND p.id = $3 AND p.project_id = j.project_id AND r.machine_id = $7",
                    &[
                        &run_id,
                        &claim.scheduler_owner,
                        &execution_id,
                        &project_id,
                        &error,
                        &now,
                        &machine_id,
                    ],
                )
                .await
                .map_err(storage_error)?;
            Ok(changed != 0)
        })
        .await
    }

    pub async fn count_running(
        db: &impl GenericClient,
        machine_id: Uuid,
    ) -> Result<i64, DomainError> {
        let row = db
            .query_one(COUNT_RUNNING, &[&machine_id])
            .await
            .map_err(storage_error)?;
        row.try_get(0).map_err(storage_error)
    }

    pub(crate) async fn count_running_in(
        tx: &Transaction<'_>,
        machine_id: Uuid,
    ) -> Result<i64, DomainError> {
        tx.query_one(COUNT_RUNNING, &[&machine_id])
            .await
            .map_err(storage_error)?
            .try_get(0)
            .map_err(storage_error)
    }

    pub async fn get(
        db: &Client,
        project_id: Uuid,
        run_id: Uuid,
    ) -> Result<Option<CronRun>, DomainError> {
        Self::get_scoped(db, Some(project_id), run_id).await
    }

    pub(crate) async fn get_scoped(
        db: &Client,
        project_id: Option<Uuid>,
        run_id: Uuid,
    ) -> Result<Option<CronRun>, DomainError> {
        let query = format!("{SCOPED_HISTORY} AND r.id = $2");
        db.query_opt(&query, &[&project_id, &run_id])
            .await
            .map_err(storage_error)?
            .as_ref()
            .map(read_history_row)
            .transpose()
    }

    pub(crate) async fn list_recent(
        db: &Client,
        project_id: Option<Uuid>,
        job_id: Uuid,
        limit: i64,
    ) -> Result<Vec<CronRun>, DomainError> {
        let query = format!(
            "{SCOPED_HISTORY} AND r.cron_job_id = $2 ORDER BY r.triggered_at DESC, r.id DESC LIMIT $3"
        );
        db.query(&query, &[&project_id, &job_id, &limit])
            .await
            .map_err(storage_error)?
            .iter()
            .map(read_history_row)
            .collect()
    }

    pub async fn list(
        db: &Client,
        project_id: Uuid,
        job_id: Uuid,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> Result<Page<CronRun>, DomainError> {
        let page = PageRequest::new(limit, cursor)?;
        let query = format!(
            "{SCOPED_HISTORY} AND r.cron_job_id = $2
            AND ($3::timestamptz IS NULL OR (r.created_at, r.id) < ($3, $4::uuid))
            ORDER BY r.created_at DESC, r.id DESC LIMIT $5"
        );
        let rows = db
            .query(
                &query,
                &[
                    &project_id,
                    &job_id,
                    &page.created_at,
                    &page.id,
                    &page.fetch_count(),
                ],
            )
            .await
            .map_err(storage_error)?;
        page.finish(rows, read_history_row)
    }
}

fn read_history_row(row: &Row) -> Result<CronRun, DomainError> {
    let mut run = CronRun::from_row(row)?;
    let child = if let Some(id) = &run.pipeline_execution_id {
        Some((ChildType::PipelineExecution, id, "pipeline_status"))
    } else {
        run.agent_run_id
            .as_ref()
            .map(|id| (ChildType::AgentRun, id, "agent_status"))
    };
    if let Some((kind, id, source)) = child {
        let status: Option<String> = row.try_get(source).map_err(storage_error)?;
        let terminal = matches!(
            (kind, status.as_deref()),
            (
                ChildType::PipelineExecution,
                Some("completed" | "failed" | "cancelled")
            ) | (
                ChildType::AgentRun,
                Some("success" | "error" | "timeout" | "cancelled")
            )
        );
        run.child = Some(CronRunChild {
            kind,
            id: id.clone(),
            missing: status.is_none(),
            status,
            terminal,
        });
    }
    Ok(run)
}
