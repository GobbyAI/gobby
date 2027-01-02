use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex as SyncMutex, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{SubsecRound, Utc};
use gobby_codeindex::jobs::prune as code_index_prune;
use gobby_core::domain_error::{DomainError, DomainErrorClass as Class};
use gobby_core::family::LeaseState;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::write_fence::WriteFence;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::executor::{ActionResult, action_timeout};
use gobby_cron::jobs::CODE_INDEX_PRUNE_HANDLER;
use gobby_cron::model::{ActionType, CronJob, RunStatus};
use gobby_cron::output_files::OutputFiles;
use gobby_cron::protection::{self, ProtectedRun};
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{
    ClaimedRun, RECONCILIATION_PENDING, RecoveryReport, RunOutcome, SchedulerConfig, StopSignal,
    is_commit_unknown, is_write_timeout,
};
use gobby_cron::system_jobs::{FeedbackOutcome, SystemJobAction, recover_feedback_outcome};
use gobby_pipelines::runs::RunControl;
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;
use uuid::Uuid;

use crate::agent_workspace_maintenance::run_workspace_cron;
use crate::lifecycle::worker_exchange::{ExchangeClient, ExchangeError, LEASE_LOSS_BOUND};
use crate::periodic::driver::Backoff;
use crate::periodic::registry::BoundStep;
use crate::periodic::{NativeFuture, NativeOutcome, NativeStep, NativeStop, Registry};

use super::actions::DomainActions;
use super::production::NativeCronHandlers;
use super::{CLEANUP_GROUP, CronRuntime, TICK_GROUP};

mod pipelines;

#[cfg(all(test, unix))]
mod fence_tests;
#[cfg(all(test, unix))]
mod nightly_tests;
#[cfg(all(test, unix))]
mod tests;
#[cfg(all(test, unix))]
mod timeout_tests;

pub struct CronSettings {
    pub scheduler: SchedulerConfig,
    /// The action deadline, before the stale-run reconciliation grace period.
    pub running_timeout: Duration,
    pub shell_pipe_drain_grace: Duration,
    pub check_interval_seconds: u64,
    pub cleanup_after_days: i64,
}

type Work = Pin<Box<dyn Future<Output = Option<RunOutcome>> + Send>>;
type Event = Pin<Box<dyn Future<Output = ()> + Send>>;
type StopDeadline = watch::Receiver<Option<std::time::Instant>>;
type Dispatch = dyn Fn(ClaimedRun, Arc<CronSettings>, watch::Receiver<bool>, StopDeadline) -> Work
    + Send
    + Sync;

/// Services supplied when the native cron family is activated on a hub.
pub struct CronBinding {
    pool: Arc<Pool>,
    handlers: Option<Arc<NativeCronHandlers>>,
    native_names: Vec<&'static str>,
    authority: Option<watch::Receiver<LeaseState>>,
    capture: Box<dyn Fn() -> Result<CronSettings> + Send + Sync>,
    dispatch: Box<Dispatch>,
    emit: Box<dyn Fn(Uuid) -> Event + Send + Sync>,
    output_files: Option<OutputFiles>,
    domain_actions: Option<DomainActions>,
    native_pipeline_control: Option<Arc<RunControl>>,
    workspace_maintenance_root: Option<PathBuf>,
    #[cfg(unix)]
    dream_job: Option<gobby_core::family::FamilyContext>,
    system_handler_jobs: Option<gobby_core::family::FamilyContext>,
}

impl CronBinding {
    pub fn new<W, E>(
        pool: Arc<Pool>,
        capture: impl Fn() -> Result<CronSettings> + Send + Sync + 'static,
        dispatch: impl Fn(ClaimedRun, Arc<CronSettings>, watch::Receiver<bool>, StopDeadline) -> W
        + Send
        + Sync
        + 'static,
        emit: impl Fn(Uuid) -> E + Send + Sync + 'static,
    ) -> Self
    where
        W: Future<Output = Option<RunOutcome>> + Send + 'static,
        E: Future<Output = ()> + Send + 'static,
    {
        Self {
            pool,
            handlers: None,
            native_names: Vec::new(),
            authority: None,
            capture: Box::new(capture),
            dispatch: Box::new(move |claimed, settings, stop, deadline| {
                Box::pin(dispatch(claimed, settings, stop, deadline))
            }),
            emit: Box::new(move |id| Box::pin(emit(id))),
            output_files: None,
            domain_actions: None,
            native_pipeline_control: None,
            workspace_maintenance_root: None,
            #[cfg(unix)]
            dream_job: None,
            system_handler_jobs: None,
        }
    }

    pub fn with_output_files(mut self, files: OutputFiles) -> Self {
        self.output_files = Some(files);
        self
    }

    #[cfg(unix)]
    pub(super) fn with_dream_job(mut self, context: gobby_core::family::FamilyContext) -> Self {
        if self.native_names.contains(&super::memory_dream::HANDLER) {
            self.dream_job = Some(context);
        }
        self
    }

    pub fn with_domain_worker(mut self, exchange: watch::Receiver<Option<ExchangeClient>>) -> Self {
        self.domain_actions = Some(DomainActions::new(exchange));
        self
    }

    pub(crate) fn with_native_pipeline_control(mut self, control: Arc<RunControl>) -> Self {
        self.native_pipeline_control = Some(control);
        self
    }

    pub(super) fn with_authority(mut self, authority: watch::Receiver<LeaseState>) -> Self {
        self.authority = Some(authority);
        self
    }

    pub(crate) fn with_native_handlers(
        mut self,
        names: Vec<&'static str>,
        handlers: Option<Arc<NativeCronHandlers>>,
    ) -> Self {
        self.native_names = names;
        self.handlers = handlers;
        self
    }

    /// Route the system workspace backup to its native owner after activation.
    pub fn with_workspace_maintenance(mut self, root: PathBuf) -> Self {
        self.workspace_maintenance_root = Some(root);
        self
    }

    pub(super) fn with_system_handler_jobs(
        mut self,
        ctx: gobby_core::family::FamilyContext,
    ) -> Self {
        self.system_handler_jobs = Some(ctx);
        self
    }

    fn workspace_maintenance_for(&self, job: &CronJob) -> Option<&Path> {
        self.workspace_maintenance_root.as_deref().filter(|_| {
            job.is_system && SystemJobAction::for_job(job) == Some(SystemJobAction::AgentWorkspaces)
        })
    }
}

/// How long a recovery that cannot get its locks starts new tries: daemon readiness waits
/// behind it.
#[cfg(not(test))]
const RECOVERY_LIMIT: Duration = Duration::from_secs(60);
#[cfg(test)]
const RECOVERY_LIMIT: Duration = Duration::from_secs(6);

/// The tries of one write that must not get lost: a growing wait between them, one warning at
/// the first failure and one line at the end. Logs carry the fixed code, never server text.
struct Tries {
    write: &'static str,
    run_id: Option<Uuid>,
    started: Instant,
    failed: u32,
    backoff: Backoff,
}

impl Tries {
    fn new(write: &'static str, run_id: Option<Uuid>) -> Self {
        Self {
            write,
            run_id,
            started: Instant::now(),
            failed: 0,
            backoff: Backoff::new(),
        }
    }

    /// Whether to write again after `error`, once the wait is over: only after a timeout or an
    /// unknown COMMIT, and never after a stop.
    async fn again(&mut self, stop: &StopSignal, error: &DomainError) -> bool {
        if !(is_write_timeout(error) || is_commit_unknown(error)) {
            return false;
        }
        self.failed += 1;
        if self.failed == 1 {
            tracing::warn!(run_id = ?self.run_id, code = code(error), "{} was not stored; trying again", self.write);
        }
        tokio::select! {
            biased;
            () = stop.requested() => false,
            () = tokio::time::sleep(self.backoff.next_wait()) => true,
        }
    }

    fn stored(&self) {
        if self.failed > 0 {
            tracing::info!(run_id = ?self.run_id, failed = self.failed, "{} went through", self.write);
        }
    }

    fn ended(&self, error: &DomainError) {
        if self.failed > 0 {
            tracing::warn!(run_id = ?self.run_id, failed = self.failed, code = code(error), "{} ended without its write", self.write);
        }
    }
}

fn code(error: &DomainError) -> &str {
    error
        .detail()
        .and_then(|detail| detail["code"].as_str())
        .unwrap_or(error.class().as_str())
}

pub(crate) struct CronLease {
    binding: Arc<CronBinding>,
    authority: FenceCapture,
    runtime: Mutex<CronRuntime>,
    stop: StopSignal,
    stop_deadline: watch::Sender<Option<std::time::Instant>>,
    worker_proof: Option<SyncMutex<Option<ExchangeClient>>>,
    // User jobs share the R4 step's fence and overlap guard after the system row retires.
    code_index_prune: OnceLock<Arc<dyn NativeStep>>,
}

impl CronLease {
    pub(crate) fn new(
        binding: Arc<CronBinding>,
        mut runtime: CronRuntime,
        require_worker_proof: bool,
        fence: &WriteFence,
    ) -> Result<Arc<Self>> {
        let authority = binding
            .pool
            .capture_fence_for(fence)
            .context("native cron requires a matching armed hub lease")?;
        if let Some(files) = &binding.output_files {
            runtime.scheduler.set_output_files(files.clone());
        }
        let stop = runtime.scheduler.stop_signal();
        Ok(Arc::new(Self {
            binding,
            authority,
            runtime: Mutex::new(runtime),
            stop,
            stop_deadline: watch::channel(None).0,
            worker_proof: require_worker_proof.then(|| SyncMutex::new(None)),
            code_index_prune: OnceLock::new(),
        }))
    }

    #[cfg(unix)]
    pub(crate) fn set_worker_proof(&self, client: Option<ExchangeClient>) {
        if let Some(proof) = &self.worker_proof {
            *proof.lock().unwrap_or_else(PoisonError::into_inner) = client;
        }
    }

    fn require_worker_proof(&self) -> Result<(), DomainError> {
        self.require_authority()?;
        if self.worker_proof.as_ref().is_none_or(|proof| {
            proof
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .is_some_and(ExchangeClient::is_open)
        }) {
            Ok(())
        } else {
            Err(DomainError::new(
                Class::Unavailable,
                "Cron ownership has not been proven",
            ))
        }
    }

    fn require_authority(&self) -> Result<(), DomainError> {
        if let Some(authority) = &self.binding.authority {
            let state = *authority.borrow();
            let closed = authority.has_changed().is_err();
            if state == LeaseState::Lost || closed {
                self.request_stop_by(Instant::now() + LEASE_LOSS_BOUND);
            }
            if state != LeaseState::Active || closed {
                return Err(DomainError::new(
                    Class::Unavailable,
                    "native cron lease is inactive",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn successor(&self, owner_id: Uuid) -> Result<CronRuntime> {
        self.request_stop_by(Instant::now() + LEASE_LOSS_BOUND);
        let predecessor = self
            .runtime
            .try_lock()
            .context("the predecessor cron owner is busy")?;
        Ok(CronRuntime {
            scheduler: predecessor.scheduler.successor(owner_id),
        })
    }

    pub(crate) fn bind(self: &Arc<Self>, registry: &Registry) -> Result<()> {
        for group in [CronGroup::Tick, CronGroup::Cleanup] {
            registry
                .bind_native(
                    group.step(),
                    Arc::new(CronStep {
                        lease: Arc::clone(self),
                        group,
                    }),
                )
                .map_err(|error| anyhow::anyhow!("native cron binding refused: {error:?}"))?;
        }
        if let Some(BoundStep::Shared(step)) = registry.native(code_index_prune::STEP) {
            self.code_index_prune
                .set(step)
                .map_err(|_| anyhow::anyhow!("code-index prune is already bound to native cron"))?;
        }
        Ok(())
    }

    pub(crate) async fn recover(&self) -> Result<RecoveryReport> {
        #[cfg(unix)]
        if let Some(context) = &self.binding.dream_job {
            self.require_authority()?;
            if let Err(error) = self
                .authority
                .clone()
                .scope(super::memory_dream::reconcile_at_start(
                    &self.binding.pool,
                    context,
                ))
                .await
            {
                context.degraded().mark("memory_dream_cron");
                tracing::warn!(target: "gobby.lifecycle", %error, "nightly memory dream job reconciliation failed");
            }
        }
        let mut tries = Tries::new("cron recovery", None);
        loop {
            // Each try needs the lease. A stopped scheduler refuses, so no try after the stop
            // writes.
            let recovered = {
                let mut runtime = self.runtime.lock().await;
                match self.require_authority() {
                    Ok(()) => {
                        self.authority
                            .clone()
                            .scope(async {
                                let now = Utc::now();
                                if let Some(ctx) = &self.binding.system_handler_jobs {
                                    super::system_handler_jobs::reconcile(
                                        ctx,
                                        &self.binding.pool,
                                        &self.binding.native_names,
                                        now,
                                    )
                                    .await?;
                                }
                                runtime.recover(&self.binding.pool, now).await
                            })
                            .await
                    }
                    Err(refusal) => Err(refusal),
                }
            };
            let error = match recovered {
                Ok(report) => {
                    tries.stored();
                    return Ok(report);
                }
                Err(error) => error,
            };
            // A second pass after an unknown COMMIT would report nothing of the first.
            if !is_write_timeout(&error) || !tries.again(&self.stop, &error).await {
                tries.ended(&error);
                return Err(error.into());
            }
            if tries.started.elapsed() >= RECOVERY_LIMIT {
                tracing::error!(
                    failed = tries.failed,
                    code = code(&error),
                    "cron recovery gave up; the scheduler stays off until the next recovery order"
                );
                return Err(error.into());
            }
        }
    }

    pub(crate) async fn protected_runs(&self) -> Result<Vec<ProtectedRun>, DomainError> {
        self.require_authority()?;
        let timeout = (self.binding.capture)()
            .map_err(|_| {
                DomainError::new(
                    Class::Unavailable,
                    "Cron scheduler configuration is unavailable",
                )
            })?
            .running_timeout;
        let (machine, owner) = self.runtime.lock().await.scheduler.protection_owner()?;
        let db = self.binding.pool.get().await.map_err(|_| {
            DomainError::new(Class::Unavailable, "Cron scheduler storage is unavailable")
        })?;
        let runs = protection::list(&**db, machine, owner, Utc::now(), timeout).await?;
        drop(db);
        self.runtime.lock().await.scheduler.require_reconciled()?;
        Ok(runs)
    }

    fn request_stop_by(&self, deadline: Instant) {
        let deadline = deadline.into_std();
        self.stop_deadline.send_if_modified(|previous| {
            if previous.is_some_and(|previous| previous <= deadline) {
                return false;
            }
            *previous = Some(deadline);
            true
        });
        self.stop.request();
    }

    pub(crate) async fn stop(&self, bound: Duration) {
        let deadline = Instant::now() + bound;
        self.request_stop_by(deadline);
        if tokio::time::timeout_at(deadline, async {
            self.runtime.lock().await.scheduler.stop().await;
        })
        .await
        .is_err()
        {
            tracing::warn!("cron workers outlived the lease stop bound");
        }
    }

    pub(super) async fn tick(self: &Arc<Self>, settings: Arc<CronSettings>) -> Result<()> {
        let mut runtime = self.runtime.lock().await;
        self.require_worker_proof()?;
        let claimed = runtime
            .tick(&self.binding.pool, &settings.scheduler, Utc::now())
            .await?;
        for claim in claimed {
            self.track(&mut runtime, claim, Arc::clone(&settings))?;
        }
        Ok(())
    }

    pub(crate) async fn manual(
        self: &Arc<Self>,
        project: Uuid,
        job: Uuid,
    ) -> Result<ManualAdmission, DomainError> {
        let settings = Arc::new((self.binding.capture)().map_err(|_| {
            DomainError::new(
                Class::Unavailable,
                "Cron scheduler configuration is unavailable",
            )
        })?);
        let mut runtime = self.runtime.lock().await;
        self.require_worker_proof()?;
        let admission = runtime
            .manual(
                &self.binding.pool,
                project,
                job,
                &settings.scheduler,
                Utc::now(),
            )
            .await?;
        if let ManualAdmission::Admitted(claim) = &admission
            && !self.track(&mut runtime, (**claim).clone(), settings)?
        {
            return Err(DomainError::new(Class::Conflict, RECONCILIATION_PENDING));
        }
        Ok(admission)
    }

    fn track(
        self: &Arc<Self>,
        runtime: &mut CronRuntime,
        claim: ClaimedRun,
        settings: Arc<CronSettings>,
    ) -> Result<bool, DomainError> {
        let run_id = Uuid::parse_str(&claim.run.id).map_err(DomainError::internal)?;
        let lease = Arc::clone(self);
        Ok(runtime.scheduler.track(run_id, |stop| async move {
            let work = lease.dispatch(run_id, claim, settings, stop);
            if let Some(mut authority) = lease.binding.authority.clone() {
                tokio::pin!(work);
                tokio::select! {
                    biased;
                    _ = authority.wait_for(|state| *state != LeaseState::Active) => {}
                    () = &mut work => return,
                }
                // Release the watch borrow before waiting for cooperative cleanup.
                lease.request_stop_by(Instant::now() + LEASE_LOSS_BOUND);
                work.await;
            } else {
                work.await;
            }
        }))
    }

    async fn dispatch(
        &self,
        run_id: Uuid,
        claim: ClaimedRun,
        settings: Arc<CronSettings>,
        mut stop: watch::Receiver<bool>,
    ) {
        if *stop.borrow() || self.require_authority().is_err() {
            return;
        }
        if claim.job.action_type == ActionType::Pipeline
            && let Some(control) = &self.binding.native_pipeline_control
        {
            if self
                .authority
                .clone()
                .scope(self.dispatch_pipeline(control, run_id, &claim, &settings, stop))
                .await
                .is_err()
            {
                tracing::warn!(%run_id, "native cron pipeline dispatch failed");
            }
            return;
        }
        let handler = (claim.job.action_type == ActionType::Handler)
            .then(|| claim.job.action_config.get("handler")?.as_str())
            .flatten();
        let outcome = if let Some(root) = self.binding.workspace_maintenance_for(&claim.job) {
            let work = run_native_workspace_job(root, &claim.job, settings.running_timeout);
            tokio::select! {
                biased;
                _ = stop.wait_for(|stopping| *stopping) => None,
                result = work => Some(result),
            }
        } else if handler == Some(CODE_INDEX_PRUNE_HANDLER)
            && let Some(step) = self.code_index_prune.get()
        {
            let step = Arc::clone(step);
            let prune = move |_, _, stop| {
                let work = step.run(NativeStop(stop));
                let outcome: Pin<Box<dyn Future<Output = RunOutcome> + Send>> =
                    Box::pin(async move {
                        let result = work.await;
                        if !result.ok {
                            RunOutcome::Failed(
                                result
                                    .error
                                    .unwrap_or_else(|| "code-index prune failed".into()),
                            )
                        } else if result.count.is_some() {
                            RunOutcome::Completed
                        } else {
                            RunOutcome::Skipped
                        }
                    });
                outcome
            };
            Some(super::production::run_handler(&prune, claim, settings, stop.clone()).await)
        } else if let Some(name) = handler.filter(|name| self.binding.native_names.contains(name)) {
            let callback = self
                .binding
                .handlers
                .as_ref()
                .and_then(|handlers| handlers.get(name));
            Some(match callback {
                #[cfg(unix)]
                Some(callback) if name == super::memory_dream::HANDLER => {
                    self.authority
                        .clone()
                        .scope(super::production::run_handler(
                            callback,
                            claim,
                            settings,
                            stop.clone(),
                        ))
                        .await
                }
                Some(callback) => {
                    super::production::run_handler(callback, claim, settings, stop.clone()).await
                }
                None => RunOutcome::Failed("native_cron_handler_unavailable".into()),
            })
        } else if let Some(actions) = &self.binding.domain_actions
            && claim.job.action_type != ActionType::Shell
        {
            if self
                .dispatch_domain(actions, run_id, &claim, &settings, stop)
                .await
                .is_err()
            {
                tracing::warn!(%run_id, "cron domain dispatch failed");
            }
            return;
        } else {
            (self.binding.dispatch)(
                claim,
                settings,
                stop.clone(),
                self.stop_deadline.subscribe(),
            )
            .await
        };
        let Some(outcome) = outcome else {
            return;
        };
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopping| *stopping) => {},
            result = self.complete(run_id, outcome) => if result.is_err() {
                tracing::warn!(%run_id, "cron completion failed");
            },
        }
    }

    pub(super) async fn complete(&self, run_id: Uuid, outcome: RunOutcome) -> Result<bool> {
        // When the work ended, whichever try stores it, in the microseconds that are stored.
        let ended = Utc::now().trunc_subsecs(6);
        let pool = &self.binding.pool;
        let mut tries = Tries::new("cron completion", Some(run_id));
        let mut unknown = false;
        let committed = loop {
            let result = {
                let mut runtime = self.runtime.lock().await;
                let authority = self.require_authority();
                if authority.is_ok() && self.stop.is_requested() {
                    return Ok(false);
                }
                let scheduler = &mut runtime.scheduler;
                match authority {
                    Ok(()) => match scheduler.finish(pool, run_id, outcome.clone(), ended).await {
                        // The run is no longer open: an earlier try may have closed it.
                        Ok(false) if unknown => {
                            scheduler.finished(pool, run_id, &outcome, ended).await
                        }
                        result => result,
                    },
                    Err(refusal) => Err(refusal),
                }
            };
            match result {
                Ok(committed) => {
                    tries.stored();
                    break committed;
                }
                Err(error) => {
                    unknown |= is_commit_unknown(&error);
                    if !tries.again(&self.stop, &error).await {
                        tries.ended(&error);
                        return Err(error.into());
                    }
                }
            }
        };
        if committed {
            (self.binding.emit)(run_id).await;
        }
        Ok(committed)
    }

    async fn dispatch_domain(
        &self,
        actions: &DomainActions,
        run_id: Uuid,
        claim: &ClaimedRun,
        settings: &CronSettings,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        let prepared = action_timeout(
            claim.job.action_config.get("timeout_seconds"),
            settings.running_timeout,
        )
        .map_err(|error| error.to_string())
        .and_then(|budget| actions.claim(claim).map(|worker| (worker, budget)));
        let (worker, budget) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|stopping| *stopping) => {},
                    result = self.complete(run_id, RunOutcome::Failed(error)) => { result?; },
                }
                return Ok(());
            }
        };
        let dispatch = async {
            let result = worker.initial(budget).await;
            if claim.job.action_type == ActionType::AgentSpawn
                && matches!(result, Err(ExchangeError::Unknown | ExchangeError::Closed))
            {
                // Keep the row out of the orphan sweep until the old worker can no longer spawn.
                actions.wait_for_replacement(worker.generation()).await;
            }
            let (outcome, reported_child) = match result {
                Ok(result) if result.awaiting_feedback() => (
                    self.domain_recovery(run_id, claim, &ExchangeError::Unknown)
                        .await?,
                    None,
                ),
                Ok(result) => {
                    let child = result.pipeline_execution_id;
                    let outcome = match result.action() {
                        Ok(action) => Some(RunOutcome::Action(action)),
                        Err(error) => self.domain_recovery(run_id, claim, &error).await?,
                    };
                    (outcome, child)
                }
                Err(error) => (self.domain_recovery(run_id, claim, &error).await?, None),
            };
            let Some(outcome) = outcome else {
                return Ok(());
            };
            let follow = matches!(&outcome, RunOutcome::Action(action) if action.status == RunStatus::Dispatched)
                && claim.job.action_type == ActionType::Pipeline;
            if self.complete(run_id, outcome).await? && follow {
                let owner = claim
                    .run
                    .scheduler_owner
                    .as_deref()
                    .context("cron claim omitted scheduler owner")?;
                let project_id = Uuid::parse_str(&claim.job.project_id)?;
                let db = self.binding.pool.get().await?;
                let linked = Runs::get(&db, project_id, run_id).await?.filter(|run| {
                    run.status == RunStatus::Dispatched
                        && run.scheduler_owner.as_deref() == Some(owner)
                        && run.machine_id == claim.run.machine_id
                        && run.child.as_ref().is_some_and(|child| !child.missing)
                });
                let execution_id = linked
                    .and_then(|run| run.pipeline_execution_id)
                    .context("cron dispatch omitted the durable pipeline execution ID")?;
                let execution_id = Uuid::parse_str(&execution_id)?;
                anyhow::ensure!(
                    reported_child.is_none_or(|id| id == execution_id),
                    "cron worker returned a different pipeline execution"
                );
                drop(db);
                if let Some(error) = worker
                    .follow_pipeline(project_id, execution_id)
                    .await
                    .map_err(|error| anyhow::anyhow!("{error:?}"))?
                {
                    let ended = Utc::now();
                    let mut tries = Tries::new("cron pipeline failure", Some(run_id));
                    while !self.stop.is_requested() {
                        let stored = match self.require_authority() {
                            Ok(()) => {
                                Runs::fail_dispatched_pipeline(
                                    &self.binding.pool,
                                    project_id,
                                    run_id,
                                    &claim.run,
                                    execution_id,
                                    &error,
                                    ended,
                                )
                                .await
                            }
                            Err(refusal) => Err(refusal),
                        };
                        let Err(refusal) = stored else {
                            tries.stored();
                            break;
                        };
                        if !tries.again(&self.stop, &refusal).await {
                            tries.ended(&refusal);
                            return Err(refusal.into());
                        }
                    }
                }
            }
            Ok(())
        };
        let result = tokio::select! {
            biased;
            _ = stop.wait_for(|stopping| *stopping) => Ok(()),
            result = dispatch => result,
        };
        let _ = tokio::time::timeout(LEASE_LOSS_BOUND, worker.release()).await;
        result
    }

    async fn domain_recovery(
        &self,
        run_id: Uuid,
        claim: &ClaimedRun,
        error: &ExchangeError,
    ) -> Result<Option<RunOutcome>> {
        if !matches!(
            error,
            ExchangeError::Unknown | ExchangeError::OpFailed(_) | ExchangeError::Closed
        ) {
            return Ok(Some(RunOutcome::Failed(format!(
                "cron worker call failed: {error:?}"
            ))));
        }
        if SystemJobAction::for_job(&claim.job) == Some(SystemJobAction::FeedbackReview) {
            let mut backoff = Backoff::new();
            loop {
                let db = self.binding.pool.get().await?;
                let outcome = recover_feedback_outcome(&db, run_id).await?;
                drop(db);
                match outcome {
                    FeedbackOutcome::Missing => {
                        return Ok(Some(RunOutcome::Failed(format!(
                            "Feedback review outcome unavailable for {run_id}"
                        ))));
                    }
                    FeedbackOutcome::Running => tokio::time::sleep(backoff.next_wait()).await,
                    FeedbackOutcome::Finished(outcome) => {
                        return Ok(Some(RunOutcome::Action(outcome)));
                    }
                }
            }
        }
        let db = self.binding.pool.get().await?;
        if matches!(
            claim.job.action_type,
            ActionType::AgentSpawn | ActionType::Pipeline
        ) && let Some(run) =
            Runs::get(&db, Uuid::parse_str(&claim.job.project_id)?, run_id).await?
            && run.child.as_ref().is_some_and(|child| !child.missing)
        {
            return Ok(Some(RunOutcome::Action(ActionResult {
                status: RunStatus::Dispatched,
                output: run.output,
                error: None,
            })));
        }
        // The scheduler reconciles any durable child before it sweeps an untracked run.
        Ok(None)
    }

    async fn cleanup(&self, settings: &CronSettings) -> Result<()> {
        let mut runtime = self.runtime.lock().await;
        self.require_worker_proof()?;
        runtime
            .scheduler
            .cleanup(
                &self.binding.pool,
                &settings.scheduler,
                settings.cleanup_after_days,
                Utc::now(),
            )
            .await?;
        Ok(())
    }
}

async fn run_native_workspace_job(
    root: &Path,
    job: &CronJob,
    default_timeout: Duration,
) -> RunOutcome {
    let result = async {
        let budget = action_timeout(job.action_config.get("timeout_seconds"), default_timeout)?;
        tokio::time::timeout(budget, run_workspace_cron(root))
            .await
            .context("workspace backup time limit exceeded")?
    }
    .await;
    match result {
        Ok(output) => RunOutcome::Action(ActionResult {
            status: RunStatus::Completed,
            output: Some(output),
            error: None,
        }),
        Err(error) => RunOutcome::Failed(error.to_string()),
    }
}

#[derive(Clone, Copy)]
enum CronGroup {
    Tick,
    Cleanup,
}

impl CronGroup {
    fn step(self) -> &'static str {
        match self {
            Self::Tick => TICK_GROUP,
            Self::Cleanup => CLEANUP_GROUP,
        }
    }
}

struct CronStep {
    lease: Arc<CronLease>,
    group: CronGroup,
}

impl NativeStep for CronStep {
    fn run(&self, mut stop: NativeStop) -> NativeFuture {
        let lease = Arc::clone(&self.lease);
        let group = self.group;
        Box::pin(async move {
            let mut next_delay = None;
            let action = async {
                let settings = (lease.binding.capture)()?;
                match group {
                    CronGroup::Tick => {
                        next_delay =
                            Some(Duration::from_secs(settings.check_interval_seconds.max(60)));
                        lease.tick(Arc::new(settings)).await
                    }
                    CronGroup::Cleanup => lease.cleanup(&settings).await,
                }
            };
            let result = tokio::select! {
                biased;
                () = stop.stopped() => Ok(()),
                result = action => result,
            };
            NativeOutcome {
                ok: result.is_ok(),
                error: result.err().map(|error| error.to_string()),
                next_delay,
                count: None,
            }
        })
    }
}
