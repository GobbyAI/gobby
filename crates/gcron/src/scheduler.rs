use std::future::Future;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use tokio::sync::watch;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::admission::ManualAdmission;
use crate::model::{CronJob, CronRun};

pub const RECONCILIATION_PENDING: &str = "cron_reconciliation_pending";

#[derive(Debug)]
pub struct SchedulerConfig {
    pub enabled: bool,
    pub max_concurrent_jobs: u32,
    pub stale_run_timeout_seconds: i64,
    pub backoff_delays: Vec<i64>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent_jobs: 5,
            stale_run_timeout_seconds: 1440 + 120,
            backoff_delays: vec![30, 60, 300, 900, 3600],
        }
    }
}

#[derive(Debug)]
pub struct ClaimedRun {
    pub job: CronJob,
    pub run: CronRun,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub interrupted: u64,
    pub requeued: u64,
    pub dispatched: u64,
}

#[derive(Debug)]
pub enum RunOutcome {
    Completed,
    Failed(String),
    Skipped,
}

pub struct Scheduler;

impl Scheduler {
    pub fn new(_machine_id: Uuid, _owner_id: Uuid) -> Self {
        Self
    }

    /// Prepare the next owner on this machine. Its startup recovery requires the
    /// preceding lease's work to have drained.
    pub fn successor(&self, _owner_id: Uuid) -> Self {
        Self
    }

    pub async fn reconcile(
        &mut self,
        _db: &mut Client,
        _now: DateTime<Utc>,
    ) -> Result<RecoveryReport, DomainError> {
        Ok(RecoveryReport::default())
    }

    pub async fn tick(
        &mut self,
        _db: &mut Client,
        _config: &SchedulerConfig,
        _now: DateTime<Utc>,
    ) -> Result<Vec<ClaimedRun>, DomainError> {
        Ok(Vec::new())
    }

    pub async fn manual(
        &mut self,
        _db: &mut Client,
        _project_id: Uuid,
        _job_id: Uuid,
        _config: &SchedulerConfig,
        _now: DateTime<Utc>,
    ) -> Result<ManualAdmission, DomainError> {
        Ok(ManualAdmission::Missing)
    }

    pub async fn finish(
        &mut self,
        _db: &mut Client,
        _run_id: Uuid,
        _outcome: RunOutcome,
        _now: DateTime<Utc>,
    ) -> Result<bool, DomainError> {
        Ok(false)
    }

    pub fn track<F>(
        &mut self,
        _run_id: Uuid,
        _work: impl FnOnce(watch::Receiver<bool>) -> F,
    ) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        false
    }

    pub async fn stop(&mut self) {}

    pub fn require_reconciled(&self) -> Result<(), DomainError> {
        Err(DomainError::new(
            DomainErrorClass::Conflict,
            RECONCILIATION_PENDING,
        ))
    }
}
