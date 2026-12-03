use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::admission::locked_transaction;
use crate::jobs::{lock_job, storage_error};

use super::RunOutcome;

pub(super) async fn cleanup(db: &Client, days: i64, now: DateTime<Utc>) -> Result<(), DomainError> {
    let cutoff = TimeDelta::try_days(days)
        .filter(|age| *age > TimeDelta::zero())
        .and_then(|age| now.checked_sub_signed(age))
        .ok_or_else(|| DomainError::new(DomainErrorClass::Validation, "invalid cron retention"))?;
    db.execute(
        "DELETE FROM cron_runs WHERE created_at < $1 AND status NOT IN ('pending', 'running')",
        &[&cutoff],
    )
    .await
    .map_err(storage_error)?;
    Ok(())
}

pub(super) async fn sweep(
    db: &mut Client,
    machine_id: Uuid,
    owner_id: Uuid,
    timeout_seconds: i64,
    live: &[Uuid],
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let cutoff = TimeDelta::try_seconds(timeout_seconds)
        .filter(|timeout| *timeout > TimeDelta::zero())
        .and_then(|timeout| now.checked_sub_signed(timeout))
        .ok_or_else(|| {
            DomainError::new(DomainErrorClass::Validation, "invalid cron running timeout")
        })?;
    let tx = locked_transaction(db).await?;
    tx.execute(
        "UPDATE cron_runs SET status = 'failed', completed_at = $2, error = $3
         WHERE machine_id = $1 AND status = 'running' AND NOT (id = ANY($5::uuid[]))
           AND COALESCE(started_at, triggered_at, created_at) < $4",
        &[
            &machine_id,
            &now,
            &format!("Cron run exceeded running timeout ({timeout_seconds}s)"),
            &cutoff,
            &live,
        ],
    )
    .await
    .map_err(storage_error)?;
    tx.execute(
        "UPDATE cron_runs SET status = 'failed', completed_at = $3, error = $4
         WHERE machine_id = $1 AND scheduler_owner = $2 AND status IN ('pending', 'running')
           AND NOT (id = ANY($5::uuid[]))",
        &[
            &machine_id,
            &owner_id.to_string(),
            &now,
            &"Orphaned cron run had no live scheduler task at dispatch time",
            &live,
        ],
    )
    .await
    .map_err(storage_error)?;
    tx.commit().await.map_err(storage_error)?;
    Ok(())
}

pub(super) async fn reap_finished_parents(
    db: &Client,
    machine_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    db.execute(
        "UPDATE sessions s SET status = 'deleted', updated_at = $2
         FROM cron_runs r JOIN cron_jobs j ON j.id = r.cron_job_id
         LEFT JOIN pipeline_executions p ON p.id = r.pipeline_execution_id
         LEFT JOIN agent_runs a ON a.id = r.agent_run_id
         WHERE r.machine_id = $1 AND s.machine_id = r.machine_id AND s.project_id = j.project_id
           AND s.source = 'cron' AND s.status NOT IN ('deleted', 'expired')
           AND starts_with(s.external_id, 'cron-' || j.id::text || '-' || r.id::text || '-')
           AND r.status IN ('dispatched', 'completed', 'failed', 'skipped')
           AND CASE WHEN r.pipeline_execution_id IS NOT NULL THEN p.status IN ('completed', 'failed', 'cancelled')
                    WHEN r.agent_run_id IS NOT NULL THEN a.status IN ('success', 'error', 'timeout', 'cancelled')
                    ELSE r.status IN ('completed', 'failed', 'skipped') END",
        &[&machine_id, &now],
    ).await.map_err(storage_error)?;
    Ok(())
}

pub(super) async fn finish(
    db: &mut Client,
    machine_id: Uuid,
    owner_id: Uuid,
    run_id: Uuid,
    outcome: RunOutcome,
    now: DateTime<Utc>,
) -> Result<bool, DomainError> {
    let tx = locked_transaction(db).await?;
    let (status, error) = match outcome {
        RunOutcome::Completed => ("completed", None),
        RunOutcome::Failed(error) => ("failed", Some(error)),
        RunOutcome::Skipped => ("skipped", None),
    };
    let Some(row) = tx
        .query_opt(
            "SELECT cron_job_id FROM cron_runs
             WHERE id = $1 AND machine_id = $2 AND scheduler_owner = $3
               AND status IN ('pending', 'running')",
            &[&run_id, &machine_id, &owner_id.to_string()],
        )
        .await
        .map_err(storage_error)?
    else {
        return Ok(false);
    };
    let job_id: Uuid = row.try_get(0).map_err(storage_error)?;
    let Some(job) = lock_job(&tx, None, job_id).await? else {
        return Ok(false);
    };
    let changed = tx
        .execute(
            "UPDATE cron_runs SET status = $4, completed_at = $5, error = $6
             WHERE id = $1 AND machine_id = $2 AND scheduler_owner = $3
               AND status IN ('pending', 'running')",
            &[
                &run_id,
                &machine_id,
                &owner_id.to_string(),
                &status,
                &now,
                &error,
            ],
        )
        .await
        .map_err(storage_error)?;
    if changed == 0 {
        return Ok(false);
    }
    let failures = if status == "failed" {
        i32::try_from(job.consecutive_failures + 1).unwrap_or(i32::MAX)
    } else {
        0
    };
    tx.execute(
        "UPDATE cron_jobs SET last_run_at = $2, last_status = $3, updated_at = $2,
             consecutive_failures = $4
         WHERE id = $1",
        &[&job_id, &now, &status, &failures],
    )
    .await
    .map_err(storage_error)?;
    tx.commit().await.map_err(storage_error)?;
    Ok(true)
}
