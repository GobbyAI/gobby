mod actions;
mod binding;
#[cfg(unix)]
pub(crate) mod memory_dream;
mod operator;
mod production;
mod system_handler_jobs;
pub(crate) use operator::operator_service;
pub use production::NativeCronHandlers;
pub(crate) use production::{
    bind_production, check_output_schema, install_output_files, scheduler_cut,
};
pub(crate) use system_handler_jobs::{NIGHTLY_HANDLER, WORKSPACE_HANDLER, nightly_cut};

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../gcron/tests/support/mod.rs"]
pub(crate) mod test_support;

use std::future::Future;

use chrono::{DateTime, Utc};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::scheduler::{ClaimedRun, RecoveryReport, RunOutcome, Scheduler, SchedulerConfig};
use uuid::Uuid;

use crate::lifecycle::worker_handshake::RunnerMode;
use crate::periodic::{AdmissionDeps, GroupOrigin, GroupSpec, SegmentSpec, steps};

pub(crate) use binding::CronLease;
pub use binding::{CronBinding, CronSettings};

const TICK_GROUP: &str = "cron-tick";
const CLEANUP_GROUP: &str = "cron-cleanup";

pub(crate) fn legacy_periodic_step(group: &str) -> Option<&'static str> {
    match group {
        TICK_GROUP => Some("check-due-jobs"),
        CLEANUP_GROUP => Some("run-history-cleanup"),
        _ => None,
    }
}

pub struct CronRuntime {
    scheduler: Scheduler,
}

impl CronRuntime {
    pub fn prepare(
        runner: RunnerMode,
        deps: AdmissionDeps,
        lease_active: bool,
        backend: RouteBackend,
        machine_id: Uuid,
        owner_id: Uuid,
    ) -> Option<Self> {
        (runner == RunnerMode::Rust && deps.hub && lease_active && backend == RouteBackend::Native)
            .then(|| Self {
                scheduler: Scheduler::new(machine_id, owner_id),
            })
    }

    pub fn groups(native: Option<&Self>) -> Vec<GroupSpec> {
        Self::group_specs(native.is_some())
    }

    pub(crate) fn group_specs(native: bool) -> Vec<GroupSpec> {
        let mut groups = steps::groups();
        if native {
            for group in &mut groups {
                if matches!(group.group.as_str(), TICK_GROUP | CLEANUP_GROUP) {
                    group.origin = GroupOrigin::LeaseNative;
                    group.segments = vec![SegmentSpec::Native {
                        step: group.group.clone(),
                        skip_rest_on_error: false,
                        error_scope: group.group.clone(),
                    }];
                }
            }
        }
        groups
    }

    pub async fn recover(
        &mut self,
        db: &Pool,
        now: DateTime<Utc>,
    ) -> Result<RecoveryReport, DomainError> {
        self.scheduler.reconcile(db, now).await
    }

    pub async fn tick(
        &mut self,
        db: &Pool,
        config: &SchedulerConfig,
        now: DateTime<Utc>,
    ) -> Result<Vec<ClaimedRun>, DomainError> {
        self.scheduler.tick(db, config, now).await
    }

    pub async fn manual(
        &mut self,
        db: &Pool,
        project_id: Uuid,
        job_id: Uuid,
        config: &SchedulerConfig,
        now: DateTime<Utc>,
    ) -> Result<ManualAdmission, DomainError> {
        self.scheduler
            .manual(db, project_id, job_id, config, now)
            .await
    }

    pub async fn finish<E>(
        &mut self,
        db: &Pool,
        run_id: Uuid,
        outcome: RunOutcome,
        now: DateTime<Utc>,
        emit: impl FnOnce(Uuid) -> E,
    ) -> Result<bool, DomainError>
    where
        E: Future<Output = ()>,
    {
        let committed = self.scheduler.finish(db, run_id, outcome, now).await?;
        if committed {
            emit(run_id).await;
        }
        Ok(committed)
    }
}
