use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use serde::Serialize;
use tokio_postgres::GenericClient;
use uuid::Uuid;

/// One restart-protected run held by the active cron scheduler.
#[derive(Debug, Serialize)]
pub struct ProtectedRun {
    pub run_id: Uuid,
    pub job_id: Uuid,
    pub job_name: String,
    pub started_at: String,
    pub elapsed_seconds: f64,
    pub remaining_seconds: f64,
}

pub type ProtectedQuery =
    dyn Fn() -> BoxFut<'static, Result<Vec<ProtectedRun>, DomainError>> + Send + Sync;

#[derive(Clone)]
pub struct ProtectedService(pub Arc<ProtectedQuery>);

pub async fn list(
    _db: &impl GenericClient,
    _machine_id: Uuid,
    _scheduler_owner: Uuid,
    _now: DateTime<Utc>,
    _default_timeout: Duration,
) -> Result<Vec<ProtectedRun>, DomainError> {
    Ok(Vec::new())
}
