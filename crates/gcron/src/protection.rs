//! Restart leases held by the active local scheduler's protected runs.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use serde::Serialize;
use serde_json::Value;
use tokio_postgres::GenericClient;
use uuid::Uuid;

use crate::executor::{action_timeout, truthy};
use crate::jobs::storage_error;
use crate::model::wire_time;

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

impl ProtectedService {
    pub async fn list(&self) -> Result<Vec<ProtectedRun>, DomainError> {
        (self.0)().await
    }
}

pub async fn list(
    db: &impl GenericClient,
    machine_id: Uuid,
    scheduler_owner: Uuid,
    now: DateTime<Utc>,
    default_timeout: Duration,
) -> Result<Vec<ProtectedRun>, DomainError> {
    let rows = db
        .query(
            "SELECT r.id, j.id, j.name, COALESCE(r.started_at, r.triggered_at), j.action_config
               FROM cron_runs AS r JOIN cron_jobs AS j ON j.id = r.cron_job_id
              WHERE r.machine_id = $1 AND r.scheduler_owner = $2
                AND r.status IN ('pending', 'running')
              ORDER BY r.created_at, r.id",
            &[&machine_id, &scheduler_owner.to_string()],
        )
        .await
        .map_err(storage_error)?;
    let mut protected = Vec::new();
    for row in rows {
        let config: Value = row.try_get(4).map_err(storage_error)?;
        if !config.get("restart_protected").is_some_and(truthy) {
            continue;
        }
        let started_at: DateTime<Utc> = row.try_get(3).map_err(storage_error)?;
        let elapsed_seconds = (now - started_at).as_seconds_f64().max(0.0);
        let timeout = action_timeout(config.get("timeout_seconds"), default_timeout)?;
        let remaining_seconds = timeout.as_secs_f64() - elapsed_seconds;
        if remaining_seconds <= 0.0 {
            continue;
        }
        protected.push(ProtectedRun {
            run_id: row.try_get(0).map_err(storage_error)?,
            job_id: row.try_get(1).map_err(storage_error)?,
            job_name: row.try_get(2).map_err(storage_error)?,
            started_at: wire_time(&started_at),
            elapsed_seconds,
            remaining_seconds,
        });
    }
    Ok(protected)
}
