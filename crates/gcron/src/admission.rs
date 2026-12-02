use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::model::CronRun;

#[derive(Clone, Copy, Debug)]
pub struct AdmissionOwner {
    pub machine_id: Uuid,
    pub scheduler_owner: Uuid,
    pub max_concurrent_jobs: u32,
}

#[derive(Debug)]
pub enum ManualAdmission {
    Admitted(Box<CronRun>),
    Missing,
    Active,
    AtCapacity { running: i64 },
    Retired,
}

pub async fn admit_scheduled(
    _db: &mut Client,
    _project_id: Uuid,
    _job_id: Uuid,
    _expected_due: DateTime<Utc>,
    _owner: AdmissionOwner,
    _now: DateTime<Utc>,
) -> Result<Option<CronRun>, DomainError> {
    Ok(None)
}

pub async fn admit_manual(
    _db: &mut Client,
    _project_id: Uuid,
    _job_id: Uuid,
    _owner: AdmissionOwner,
    _now: DateTime<Utc>,
) -> Result<ManualAdmission, DomainError> {
    Ok(ManualAdmission::Missing)
}
