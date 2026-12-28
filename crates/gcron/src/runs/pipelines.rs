use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use crate::admission::lock_admission;
use crate::jobs::{lock_job, storage_error};
use crate::model::CronRun;
use crate::scheduler::ClaimedRun;
use crate::write::{stale, write};

/// The scheduler's identity for the exact pipeline occurrence it admitted.
pub struct PipelineOccurrence {
    pub job_id: Uuid,
    pub project_id: Uuid,
    pub run_id: Uuid,
    machine_id: Uuid,
    owner: String,
}

impl PipelineOccurrence {
    pub fn new(claim: &ClaimedRun) -> Result<Self, DomainError> {
        let CronRun {
            id,
            cron_job_id,
            machine_id,
            scheduler_owner,
            ..
        } = &claim.run;
        if cron_job_id != &claim.job.id {
            return Err(stale());
        }
        Ok(Self {
            job_id: Uuid::parse_str(cron_job_id).map_err(DomainError::internal)?,
            project_id: Uuid::parse_str(&claim.job.project_id).map_err(DomainError::internal)?,
            run_id: Uuid::parse_str(id).map_err(DomainError::internal)?,
            machine_id: Uuid::parse_str(machine_id).map_err(DomainError::internal)?,
            owner: scheduler_owner.clone().ok_or_else(stale)?,
        })
    }

    pub async fn active_child(&self, db: &Pool) -> Result<Option<(Uuid, String)>, DomainError> {
        let client = db.get().await.map_err(DomainError::internal)?;
        let row = client
            .query_opt(
                "SELECT p.id, p.status FROM cron_runs r
                 JOIN cron_jobs j ON j.id = r.cron_job_id
                 JOIN pipeline_executions p ON p.id = r.pipeline_execution_id
                    AND p.project_id = j.project_id
                 WHERE j.id = $1 AND j.project_id = $2 AND r.status = 'dispatched'
                   AND p.status IN ('pending', 'running', 'waiting_approval', 'interrupted')
                 ORDER BY r.created_at DESC, r.id LIMIT 1",
                &[&self.job_id, &self.project_id],
            )
            .await
            .map_err(storage_error)?;
        row.map(|row| {
            Ok((
                row.try_get(0).map_err(storage_error)?,
                row.try_get(1).map_err(storage_error)?,
            ))
        })
        .transpose()
    }

    /// Links the new running execution in its insert transaction.
    pub async fn link(
        &self,
        tx: &Transaction<'_>,
        execution: Uuid,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        lock_admission(tx).await?;
        if lock_job(tx, Some(self.project_id), self.job_id)
            .await?
            .is_none()
        {
            return Err(stale());
        }
        let output = format!("Pipeline dispatched: execution_id={execution}");
        let changed = tx
            .execute(
                "UPDATE cron_runs r SET status = 'dispatched', pipeline_execution_id = $6,
                    completed_at = $7, output = $8, error = NULL
                 FROM cron_jobs j, pipeline_executions p
                 WHERE r.id = $1 AND r.cron_job_id = $2 AND j.id = r.cron_job_id
                   AND j.project_id = $3 AND r.machine_id = $4 AND r.scheduler_owner = $5
                   AND j.action_type = 'pipeline' AND r.status = 'running'
                   AND r.agent_run_id IS NULL AND r.pipeline_execution_id IS NULL
                   AND p.id = $6 AND p.project_id = j.project_id AND p.status = 'running'",
                &[
                    &self.run_id,
                    &self.job_id,
                    &self.project_id,
                    &self.machine_id,
                    &self.owner,
                    &execution,
                    &now,
                    &output,
                ],
            )
            .await
            .map_err(storage_error)?;
        if changed == 0 {
            return Err(stale());
        }
        tx.execute(
            "UPDATE cron_jobs SET last_run_at = $2, last_status = 'dispatched', updated_at = $2,
                 consecutive_failures = 0 WHERE id = $1",
            &[&self.job_id, &now],
        )
        .await
        .map_err(storage_error)?;
        Ok(())
    }

    /// Settles only this occurrence, using its linked execution's persisted outcome.
    pub async fn settle(
        &self,
        db: &Pool,
        execution: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, DomainError> {
        let output = format!("Pipeline completed: execution_id={execution}");
        let failed = format!("Pipeline failed: execution_id={execution}");
        let cancelled = format!("Pipeline cancelled: execution_id={execution}");
        write(db, async |tx| {
            let changed = tx
                .execute(
                    "UPDATE cron_runs r
                     SET status = CASE WHEN p.status = 'completed' THEN 'completed' ELSE 'failed' END,
                         completed_at = $7,
                         output = CASE WHEN p.status = 'completed' THEN $8 ELSE r.output END,
                         error = CASE p.status WHEN 'failed' THEN COALESCE(p.failure_error, $9)
                                               WHEN 'cancelled' THEN $10 END
                     FROM cron_jobs j, pipeline_executions p
                     WHERE r.id = $1 AND r.cron_job_id = $2 AND j.id = r.cron_job_id
                       AND j.project_id = $3 AND r.machine_id = $4 AND r.scheduler_owner = $5
                       AND j.action_type = 'pipeline' AND r.status = 'dispatched'
                       AND r.agent_run_id IS NULL AND r.pipeline_execution_id = $6
                       AND p.id = $6 AND p.project_id = j.project_id
                       AND p.status IN ('completed', 'failed', 'cancelled')",
                    &[&self.run_id, &self.job_id, &self.project_id, &self.machine_id,
                        &self.owner, &execution, &now, &output, &failed, &cancelled],
                )
                .await
                .map_err(storage_error)?;
            Ok(changed != 0)
        })
        .await
    }
}
