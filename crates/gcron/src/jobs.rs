use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::model::{ActionType, CronJob};
use crate::schedule::ScheduleType;

#[derive(Debug)]
pub struct NewJob {
    pub project_id: Uuid,
    pub name: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub schedule_type: ScheduleType,
    pub cron_expr: Option<String>,
    pub interval_seconds: Option<i32>,
    pub run_at: Option<DateTime<Utc>>,
    pub timezone: String,
    pub action_type: ActionType,
    pub action_config: Map<String, Value>,
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub struct JobPatch(pub Map<String, Value>);

#[derive(Debug, Default)]
pub struct JobQuery<'a> {
    pub project_id: Option<Uuid>,
    pub enabled: Option<bool>,
    pub is_system: Option<bool>,
    pub exclude_retired: bool,
    pub limit: Option<u32>,
    pub cursor: Option<&'a str>,
}

#[derive(Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

pub struct Jobs;

impl Jobs {
    pub async fn create(
        _db: &mut Client,
        _input: NewJob,
        _now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        Err(unimplemented_repository())
    }

    pub async fn get(
        _db: &Client,
        _project_id: Uuid,
        _selector: &str,
    ) -> Result<Option<CronJob>, DomainError> {
        Err(unimplemented_repository())
    }

    pub async fn list(_db: &Client, _query: JobQuery<'_>) -> Result<Page<CronJob>, DomainError> {
        Err(unimplemented_repository())
    }

    pub async fn patch(
        _db: &mut Client,
        _project_id: Uuid,
        _id: Uuid,
        _patch: JobPatch,
        _now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        Err(unimplemented_repository())
    }

    pub async fn toggle(
        _db: &mut Client,
        _project_id: Uuid,
        _id: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        Err(unimplemented_repository())
    }

    pub async fn delete(
        _db: &mut Client,
        _project_id: Uuid,
        _id: Uuid,
    ) -> Result<bool, DomainError> {
        Err(unimplemented_repository())
    }

    pub async fn park(
        _db: &mut Client,
        _id: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        Err(unimplemented_repository())
    }

    pub async fn wake(
        _db: &mut Client,
        _id: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        Err(unimplemented_repository())
    }

    pub async fn reconcile_system_definition(
        _db: &mut Client,
        _input: NewJob,
        _now: DateTime<Utc>,
    ) -> Result<CronJob, DomainError> {
        Err(unimplemented_repository())
    }
}

pub(crate) fn unimplemented_repository() -> DomainError {
    DomainError::new(DomainErrorClass::Internal, "Cron repository unavailable")
}
