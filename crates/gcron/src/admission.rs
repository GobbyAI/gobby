use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use crate::jobs::{lock_job, retired, storage_error};
use crate::model::{CronJob, CronRun};
use crate::runs::Runs;
use crate::schedule::{ScheduleType, compute_next_run};
use crate::scheduler::ClaimedRun;
use crate::write::{WriteError, transaction, write};

#[derive(Clone, Copy, Debug)]
pub struct AdmissionOwner {
    pub machine_id: Uuid,
    pub scheduler_owner: Uuid,
    pub max_concurrent_jobs: u32,
}

#[derive(Debug)]
pub enum ManualAdmission {
    Admitted(Box<ClaimedRun>),
    Missing,
    Active,
    AtCapacity { running: i64, maximum: u32 },
    Retired { name: String },
}

/// Advance the selected due occurrence only if its run is admitted.
pub async fn admit_scheduled(
    db: &Pool,
    project_id: Uuid,
    job_id: Uuid,
    expected_due: DateTime<Utc>,
    owner: AdmissionOwner,
    now: DateTime<Utc>,
) -> Result<Option<CronRun>, DomainError> {
    Ok(
        claim_scheduled(db, project_id, job_id, expected_due, owner, now, |_| true)
            .await?
            .map(|(_, run)| run),
    )
}

pub(crate) async fn claim_scheduled(
    db: &Pool,
    project_id: Uuid,
    job_id: Uuid,
    expected_due: DateTime<Utc>,
    owner: AdmissionOwner,
    now: DateTime<Utc>,
    eligible: impl FnOnce(&CronJob) -> bool,
) -> Result<Option<(CronJob, CronRun)>, DomainError> {
    match transaction(db, async |tx| {
        admission_lock(tx, owner).await?;
        if Runs::count_running_in(tx, owner.machine_id).await?
            >= i64::from(owner.max_concurrent_jobs)
        {
            return Ok(None);
        }
        let Some(job) = lock_job(tx, Some(project_id), job_id).await? else {
            return Ok(None);
        };
        if retired(&job.name) || !eligible(&job) {
            return Ok(None);
        }

        let next_run = compute_next_run(&job.schedule(), now);
        let keep_enabled = job.schedule_type != ScheduleType::Once || next_run.is_some();
        let claimed = tx
            .execute(
                "UPDATE cron_jobs SET enabled = $2, next_run_at = $3, updated_at = $4
             WHERE id = $1 AND enabled AND next_run_at = $5 AND next_run_at <= $4",
                &[&job_id, &keep_enabled, &next_run, &now, &expected_due],
            )
            .await
            .map_err(storage_error)?;
        if claimed == 0 {
            return Ok(None);
        }
        let Some(run) = insert_run(tx, job_id, owner, now, Some(now)).await? else {
            // Roll back the schedule update when another active run won.
            return Err(WriteError::Contended);
        };
        Ok(Some((job, run)))
    })
    .await
    {
        Ok(claim) => Ok(claim),
        Err(WriteError::Contended) => Ok(None),
        Err(WriteError::Domain(error)) => Err(error),
    }
}

/// Reserve a manual run for the caller's project without moving the schedule.
pub async fn admit_manual(
    db: &Pool,
    project_id: Uuid,
    job_id: Uuid,
    owner: AdmissionOwner,
    now: DateTime<Utc>,
) -> Result<ManualAdmission, DomainError> {
    write(db, async |tx| {
        admission_lock(tx, owner).await?;
        let Some(job) = lock_job(tx, Some(project_id), job_id).await? else {
            return Ok(ManualAdmission::Missing);
        };
        if retired(&job.name) {
            return Ok(ManualAdmission::Retired { name: job.name });
        }
        let active: bool = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM cron_runs
                            WHERE cron_job_id = $1 AND status IN ('pending', 'running'))",
                &[&job_id],
            )
            .await
            .map_err(storage_error)?
            .try_get(0)
            .map_err(storage_error)?;
        if active {
            return Ok(ManualAdmission::Active);
        }
        let running = Runs::count_running_in(tx, owner.machine_id).await?;
        if running >= i64::from(owner.max_concurrent_jobs) {
            return Ok(ManualAdmission::AtCapacity {
                running,
                maximum: owner.max_concurrent_jobs,
            });
        }
        let Some(run) = insert_run(tx, job_id, owner, now, None).await? else {
            return Ok(ManualAdmission::Active);
        };
        Ok(ManualAdmission::Admitted(Box::new(ClaimedRun { job, run })))
    })
    .await
}

async fn admission_lock(tx: &Transaction<'_>, owner: AdmissionOwner) -> Result<(), DomainError> {
    if owner.max_concurrent_jobs == 0 {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "max_concurrent_jobs must be positive",
        ));
    }
    lock_admission(tx).await
}

pub(crate) async fn lock_admission(tx: &Transaction<'_>) -> Result<(), DomainError> {
    // Python uses this key and PostgreSQL's hashtext before taking any job-row lock.
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtext('cron_run_admission'))",
        &[],
    )
    .await
    .map_err(storage_error)?;
    Ok(())
}

async fn insert_run(
    tx: &Transaction<'_>,
    job_id: Uuid,
    owner: AdmissionOwner,
    now: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
) -> Result<Option<CronRun>, DomainError> {
    let status = if started_at.is_some() {
        "running"
    } else {
        "pending"
    };
    let row = tx
        .query_opt(
            "INSERT INTO cron_runs
                 (id, cron_job_id, machine_id, triggered_at, started_at, status, scheduler_owner)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (cron_job_id) WHERE status IN ('pending', 'running')
             DO NOTHING RETURNING *",
            &[
                &Uuid::new_v4(),
                &job_id,
                &owner.machine_id,
                &now,
                &started_at,
                &status,
                &owner.scheduler_owner.to_string(),
            ],
        )
        .await
        .map_err(storage_error)?;
    row.as_ref().map(CronRun::from_row).transpose()
}
