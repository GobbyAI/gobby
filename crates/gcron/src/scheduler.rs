mod maintenance;
mod recovery;

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::files_home::{DirectoryScan, Identity};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::admission::{AdmissionOwner, ManualAdmission, admit_manual, claim_scheduled};
use crate::executor::{ActionResult, ShellResult};
use crate::jobs::{Jobs, REMOVED_NAMES, storage_error};
use crate::model::{CronJob, CronRun};
use crate::output_files::OutputFiles;
use crate::runs::Runs;
use crate::write::WRITE_TIMEOUT;
pub use crate::write::{is_commit_unknown, is_write_timeout};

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

#[derive(Clone, Debug)]
pub struct ClaimedRun {
    pub job: CronJob,
    pub run: CronRun,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub interrupted: u64,
    pub requeued: u64,
    pub dispatched: u64,
    pub held: Vec<HeldRun>,
    pub staged_captures: Vec<StagedCapture>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedCapture {
    pub run_id: Uuid,
    pub identity: Identity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldRun {
    pub run_id: Uuid,
    pub reason: String,
    pub candidates: Vec<Uuid>,
}

#[derive(Clone, Debug)]
pub enum RunOutcome {
    Completed,
    Failed(String),
    Skipped,
    Action(ActionResult),
    Shell(ShellResult),
}

struct LeaseFence {
    stop: watch::Sender<bool>,
    live: Arc<()>,
    predecessor: Option<Arc<LeaseFence>>,
}

#[derive(Clone)]
pub struct StopSignal(watch::Sender<bool>);

impl StopSignal {
    pub fn request(&self) {
        self.0.send_replace(true);
    }

    pub fn is_requested(&self) -> bool {
        *self.0.borrow()
    }

    /// Ends once the stop is requested.
    pub async fn requested(&self) {
        // `self` holds a sender, so the channel cannot close first.
        let _ = self.0.subscribe().wait_for(|stopping| *stopping).await;
    }
}

impl LeaseFence {
    fn drained(&self) -> bool {
        let mut fence = Some(self);
        while let Some(lease) = fence {
            if !*lease.stop.borrow() || Arc::strong_count(&lease.live) != 1 {
                return false;
            }
            fence = lease.predecessor.as_deref();
        }
        true
    }
}

pub struct Scheduler {
    machine_id: Uuid,
    owner_id: Uuid,
    lease: Arc<LeaseFence>,
    recovered: Option<RecoveryReport>,
    authority: Option<FenceCapture>,
    workers: HashMap<Uuid, JoinHandle<()>>,
    output_files: Option<OutputFiles>,
    orphan_scan: Option<DirectoryScan>,
}

impl Scheduler {
    pub fn new(machine_id: Uuid, owner_id: Uuid) -> Self {
        Self::with_predecessor(machine_id, owner_id, None)
    }

    fn with_predecessor(
        machine_id: Uuid,
        owner_id: Uuid,
        predecessor: Option<Arc<LeaseFence>>,
    ) -> Self {
        Self {
            machine_id,
            owner_id,
            lease: Arc::new(LeaseFence {
                stop: watch::channel(false).0,
                live: Arc::new(()),
                predecessor,
            }),
            recovered: None,
            authority: None,
            workers: HashMap::new(),
            output_files: None,
            orphan_scan: None,
        }
    }

    pub fn set_output_files(&mut self, files: OutputFiles) {
        self.output_files = Some(files);
        self.orphan_scan = None;
    }

    /// Prepare the next owner on this machine. Its startup recovery requires the
    /// preceding lease's work to have drained.
    pub fn successor(&self, owner_id: Uuid) -> Self {
        let predecessor = (!self.lease.drained()).then(|| Arc::clone(&self.lease));
        let mut scheduler = Self::with_predecessor(self.machine_id, owner_id, predecessor);
        scheduler.output_files = self.output_files.clone();
        scheduler
    }

    pub async fn reconcile(
        &mut self,
        db: &Pool,
        now: DateTime<Utc>,
    ) -> Result<RecoveryReport, DomainError> {
        if *self.lease.stop.borrow()
            || self
                .lease
                .predecessor
                .as_ref()
                .is_some_and(|lease| !lease.drained())
        {
            return Err(reconciliation_pending());
        }
        if let Some(report) = &self.recovered {
            return Ok(report.clone());
        }
        if self.authority.is_none() {
            self.authority = Some(crate::write::capture(db)?);
        }
        let report = self
            .authority(db)?
            .scope(recovery::reconcile(
                db,
                self.machine_id,
                self.output_files.as_ref(),
                now,
            ))
            .await?;
        if let Some(files) = &self.output_files {
            let retried = self
                .authority(db)?
                .scope(maintenance::retry_orphans(db, files, &mut self.orphan_scan))
                .await;
            match retried {
                // The report is stored already and a second pass would lose it; each cleanup
                // retries the orphans.
                Err(error) if is_write_timeout(&error) => tracing::warn!(
                    code = WRITE_TIMEOUT,
                    "orphaned cron output was not checked in time; the next cleanup tries again"
                ),
                retried => retried?,
            }
        }
        self.recovered = Some(report.clone());
        Ok(report)
    }

    pub async fn tick(
        &mut self,
        db: &Pool,
        config: &SchedulerConfig,
        now: DateTime<Utc>,
    ) -> Result<Vec<ClaimedRun>, DomainError> {
        self.require_reconciled()?;
        if !config.enabled {
            return Ok(Vec::new());
        }
        self.authority(db)?
            .scope(async {
                let removed = Jobs::delete_removed_automation_jobs(
                    db,
                    self.output_files.as_ref(),
                    Some(&self.lease.stop),
                )
                .await;
                let removal_waits = match removed {
                    Ok(_) => false,
                    Err(error) if is_write_timeout(&error) => {
                        tracing::warn!(
                            code = WRITE_TIMEOUT,
                            "removed cron jobs could not be deleted in time; a later tick tries again"
                        );
                        true
                    }
                    Err(error) => return Err(error),
                };
                self.sweep(db, config, now).await?;
                maintenance::reap_finished_parents(db, self.machine_id, now, &self.lease.stop)
                    .await?;

                let client = db.get().await.map_err(DomainError::internal)?;
                let available = i64::from(config.max_concurrent_jobs)
                    - Runs::count_running(&**client, self.machine_id).await?;
                if available <= 0 {
                    return Ok(Vec::new());
                }
                let due = client
                    .query(
                        "SELECT id, name, project_id, next_run_at FROM cron_jobs
             WHERE enabled AND next_run_at <= $1 ORDER BY next_run_at, id",
                        &[&now],
                    )
                    .await
                    .map_err(storage_error)?;
                drop(client);
                let owner = self.admission_owner(config);
                let mut claimed = Vec::new();
                for row in due {
                    if *self.lease.stop.borrow() {
                        break;
                    }
                    // Its row may still be locked, and each claim would wait for it again.
                    if removal_waits
                        && REMOVED_NAMES
                            .contains(&row.try_get::<_, &str>("name").map_err(storage_error)?)
                    {
                        continue;
                    }
                    let job_id = row.try_get("id").map_err(storage_error)?;
                    let project_id = row.try_get("project_id").map_err(storage_error)?;
                    let expected = row.try_get("next_run_at").map_err(storage_error)?;
                    match claim_scheduled(db, project_id, job_id, expected, owner, now, |job| {
                        outside_backoff(job, config, now)
                    })
                    .await
                    {
                        Ok(Some((job, run))) => claimed.push(ClaimedRun { job, run }),
                        Ok(None) => continue,
                        Err(error) if crate::write::is_stale(&error) => return Err(error),
                        Err(error) => {
                            // An ordinary job failure leaves earlier claims with this caller.
                            tracing::warn!(%job_id, %error, "cron scheduled admission failed");
                            continue;
                        }
                    }
                    if claimed.len() as i64 >= available {
                        break;
                    }
                }
                Ok(claimed)
            })
            .await
    }

    pub async fn manual(
        &mut self,
        db: &Pool,
        project_id: Uuid,
        job_id: Uuid,
        config: &SchedulerConfig,
        now: DateTime<Utc>,
    ) -> Result<ManualAdmission, DomainError> {
        self.require_reconciled()?;
        self.authority(db)?
            .scope(async {
                self.sweep(db, config, now).await?;
                self.require_reconciled()?;
                admit_manual(db, project_id, job_id, self.admission_owner(config), now).await
            })
            .await
    }

    pub async fn cleanup(
        &mut self,
        db: &Pool,
        config: &SchedulerConfig,
        retention_days: i64,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        self.require_reconciled()?;
        if config.enabled {
            self.authority(db)?
                .scope(maintenance::cleanup(
                    db,
                    self.output_files.as_ref(),
                    retention_days,
                    now,
                    &self.lease.stop,
                ))
                .await?;
            if let Some(files) = &self.output_files
                && !*self.lease.stop.borrow()
            {
                self.authority(db)?
                    .scope(maintenance::retry_orphans(db, files, &mut self.orphan_scan))
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn finish(
        &mut self,
        db: &Pool,
        run_id: Uuid,
        outcome: RunOutcome,
        now: DateTime<Utc>,
    ) -> Result<bool, DomainError> {
        self.require_reconciled()?;
        self.authority(db)?
            .scope(maintenance::finish(
                db,
                self.machine_id,
                self.owner_id,
                run_id,
                outcome,
                now,
            ))
            .await
    }

    /// Whether an earlier [`Self::finish`] with the same `outcome` and `now` was stored, for a
    /// caller that never saw its COMMIT confirmed. `now` must hold whole microseconds, as the
    /// stored time does.
    pub async fn finished(
        &mut self,
        db: &Pool,
        run_id: Uuid,
        outcome: &RunOutcome,
        now: DateTime<Utc>,
    ) -> Result<bool, DomainError> {
        self.require_reconciled()?;
        maintenance::holds_outcome(db, self.machine_id, self.owner_id, run_id, outcome, now).await
    }

    // A scheduler that reconciled under an earlier epoch cannot adopt a
    // replacement lease when a delayed worker returns.
    fn authority(&self, db: &Pool) -> Result<FenceCapture, DomainError> {
        let admitted = crate::write::capture(db)?;
        if !self
            .authority
            .as_ref()
            .is_some_and(|capture| capture.same_authority(&admitted))
        {
            admitted.note_refused();
            return Err(crate::write::stale());
        }
        Ok(admitted)
    }

    pub fn track<F>(&mut self, run_id: Uuid, work: impl FnOnce(watch::Receiver<bool>) -> F) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.workers.retain(|_, handle| !handle.is_finished());
        if self.require_reconciled().is_err() || self.workers.contains_key(&run_id) {
            return false;
        }
        let live = Arc::clone(&self.lease.live);
        let Some(authority) = self.authority.clone() else {
            return false;
        };
        let work = authority.scope(work(self.lease.stop.subscribe()));
        self.workers.insert(
            run_id,
            tokio::spawn(async move {
                // Keep the fence alive until the work has finished its cancellation and reap.
                let _live = live;
                work.await;
            }),
        );
        true
    }

    pub fn stop_signal(&self) -> StopSignal {
        StopSignal(self.lease.stop.clone())
    }

    pub async fn stop(&mut self) {
        self.lease.stop.send_replace(true);
        while let Some((&run_id, worker)) = self.workers.iter_mut().next() {
            if let Err(error) = worker.await {
                tracing::warn!(%run_id, %error, "cron worker exited while draining");
            }
            self.workers.remove(&run_id);
        }
    }

    pub fn require_reconciled(&self) -> Result<(), DomainError> {
        if self.recovered.is_some() && !*self.lease.stop.borrow() {
            Ok(())
        } else {
            Err(reconciliation_pending())
        }
    }

    /// The local identity may expose a restart lease only after recovery succeeds.
    pub fn protection_owner(&self) -> Result<(Uuid, Uuid), DomainError> {
        self.require_reconciled()?;
        Ok((self.machine_id, self.owner_id))
    }

    fn admission_owner(&self, config: &SchedulerConfig) -> AdmissionOwner {
        AdmissionOwner {
            machine_id: self.machine_id,
            scheduler_owner: self.owner_id,
            max_concurrent_jobs: config.max_concurrent_jobs,
        }
    }

    async fn sweep(
        &mut self,
        db: &Pool,
        config: &SchedulerConfig,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        self.workers.retain(|_, handle| !handle.is_finished());
        let live: Vec<_> = self.workers.keys().copied().collect();
        maintenance::sweep(
            db,
            self.machine_id,
            self.owner_id,
            config.stale_run_timeout_seconds,
            &live,
            now,
        )
        .await
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.lease.stop.send_replace(true);
    }
}

fn reconciliation_pending() -> DomainError {
    DomainError::new(DomainErrorClass::Conflict, RECONCILIATION_PENDING)
}

fn outside_backoff(job: &CronJob, config: &SchedulerConfig, now: DateTime<Utc>) -> bool {
    let (Some(last), Some(index), Some(last_delay)) = (
        job.last_run_at,
        usize::try_from(job.consecutive_failures.saturating_sub(1)).ok(),
        config.backoff_delays.len().checked_sub(1),
    ) else {
        return true;
    };
    job.consecutive_failures == 0
        || TimeDelta::try_seconds(config.backoff_delays[index.min(last_delay)])
            .is_some_and(|delay| now.signed_duration_since(last) >= delay)
}
