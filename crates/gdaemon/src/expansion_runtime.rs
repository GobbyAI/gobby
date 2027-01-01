//! Dormant expansion runtime API.

mod store;
pub mod tools;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};

use gobby_agents::completion_wait::CompletionWaiter;
use gobby_agents::messaging::{Mailbox, WakeDispatcher};
use gobby_ai::llm::TextGenerationService;
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::project_metadata::MetadataRefusal;
use gobby_plans::expansion_runs::{self, ExpansionRun, ExpansionStatus};
use gobby_plans::guarded_files::FileError;
use gobby_tasks::closure::ClosureEvaluator;
use gobby_tasks::expansion::{close_vacated, reset_output_in};
use gobby_tasks::write::WriteError;
use tokio::sync::watch;
use uuid::Uuid;

use crate::expansion_compile::{
    AdmittedCheckoutUnavailable, CheckoutBusy, CompileError, ExpansionCompiler, RecoveredPrepare,
};
use crate::pipeline_host::ExecutionCompletions;

pub(crate) const STALE_MINUTES: i32 = 30;
const MODEL_CONTEXT: &str = "model-backed expansion requires guarded repository context";
const CHECKOUT_BUSY: &str = "prepared checkout registration is busy; retry expansion";

/// Arguments to start an expansion for a task.
pub struct StartExpansion {
    pub parent_task_id: Uuid,
    pub plan_file: Option<String>,
    pub auto_apply: bool,
    pub subscribe_caller: bool,
    pub force_new: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// Refusals at the expansion runtime boundary.
#[derive(Debug, thiserror::Error)]
pub enum ExpansionRuntimeError {
    #[error("Expansion task not found")]
    TaskNotFound,
    #[error("Expansion run not found")]
    RunNotFound,
    #[error("Expansion lease is unavailable")]
    LeaseUnavailable,
    #[error("Expansion state is temporarily unavailable")]
    Unavailable,
    #[error("Expansion state may have committed; check the durable run before retrying")]
    OutcomeUnknown,
    #[error("Expansion recovery is pending: {0}")]
    RecoveryPending(&'static str),
    #[error("{0}")]
    PlanRefused(&'static str),
    #[error("{0}")]
    ResetRefused(String),
}

impl From<WriteError> for ExpansionRuntimeError {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Invalid(reason) => Self::ResetRefused(reason),
            WriteError::NotFound(_) => Self::TaskNotFound,
            WriteError::Transaction(error) => error.into(),
            _ => Self::Unavailable,
        }
    }
}

impl From<TransactionError> for ExpansionRuntimeError {
    fn from(error: TransactionError) -> Self {
        match error {
            TransactionError::Stale(_) | TransactionError::Unfenced => Self::LeaseUnavailable,
            TransactionError::IndeterminateCommit(_)
            | TransactionError::IndeterminateCommitTimeout => Self::OutcomeUnknown,
            _ => Self::Unavailable,
        }
    }
}

/// Offers the daemon's expansion runtime over the shared completion waiter. Without one of
/// its parts nothing is offered.
pub(crate) fn install(
    ctx: &FamilyContext,
    extensions: &mut Extensions,
    pool: Arc<Pool>,
    machine: Uuid,
) {
    let missing = |part: &'static str| {
        tracing::warn!(target: "gobby.expansion", part, "The expansion runtime is not offered");
    };
    let Some(waiter) = extensions.get::<CompletionWaiter>() else {
        return missing("completion waiter");
    };
    let Some(generation) = extensions.get::<TextGenerationService>() else {
        return missing("text generation");
    };
    let Some(wakes) = extensions.get::<Arc<dyn WakeDispatcher>>() else {
        return missing("wake dispatcher");
    };
    let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), Arc::clone(wakes.as_ref())));
    let compiler = ExpansionCompiler::new(
        Arc::clone(&pool),
        generation,
        ctx.config_publisher(),
        machine,
    );
    extensions.insert(ExpansionRuntime::new(pool, compiler, waiter, mailbox));
}

/// Daemon-owned expansion execution and its completion delivery.
#[derive(Clone)]
pub struct ExpansionRuntime {
    pool: Arc<Pool>,
    compiler: Arc<ExpansionCompiler>,
    waiter: Arc<CompletionWaiter>,
    completions: Arc<ExecutionCompletions>,
    workers: Arc<Mutex<HashMap<Uuid, watch::Sender<bool>>>>,
}

impl ExpansionRuntime {
    pub fn new(
        pool: Arc<Pool>,
        compiler: ExpansionCompiler,
        waiter: Arc<CompletionWaiter>,
        mailbox: Arc<Mailbox>,
    ) -> Self {
        let completions =
            ExecutionCompletions::new(Arc::clone(&pool), Arc::clone(&waiter), mailbox);
        Self {
            pool,
            compiler: Arc::new(compiler),
            waiter,
            completions: Arc::new(completions),
            workers: Arc::default(),
        }
    }

    pub async fn start(
        &self,
        session_id: Uuid,
        request: StartExpansion,
    ) -> Result<ExpansionRun, ExpansionRuntimeError> {
        let (run, _reused) = self
            .start_reporting(session_id, None, request, None)
            .await?;
        Ok(run)
    }

    /// [`Self::start`] for a task expected in `project`, answering whether an active run was
    /// reused. With `reset` the output of earlier runs is deleted in the transaction that
    /// creates the run, and its evaluator closes the parents that leaves without children.
    async fn start_reporting(
        &self,
        session_id: Uuid,
        project: Option<Uuid>,
        request: StartExpansion,
        reset: Option<Arc<dyn ClosureEvaluator>>,
    ) -> Result<(ExpansionRun, bool), ExpansionRuntimeError> {
        let fence = self.fence()?;
        let runtime = self.clone();
        owned(fence.clone(), async move {
            runtime
                .start_admitted(session_id, project, request, reset, fence)
                .await
        })
        .await
    }

    pub async fn resume(
        &self,
        session_id: Uuid,
        run_id: Uuid,
    ) -> Result<ExpansionRun, ExpansionRuntimeError> {
        let (run, _busy) = self.resume_reporting(session_id, run_id).await?;
        Ok(run)
    }

    /// [`Self::resume`], answering whether a worker already had the run.
    async fn resume_reporting(
        &self,
        session_id: Uuid,
        run_id: Uuid,
    ) -> Result<(ExpansionRun, bool), ExpansionRuntimeError> {
        let fence = self.fence()?;
        let runtime = self.clone();
        owned(fence.clone(), async move {
            runtime.resume_admitted(session_id, run_id, fence).await
        })
        .await
    }

    pub async fn cancel(&self, run_id: Uuid) -> Result<ExpansionRun, ExpansionRuntimeError> {
        let fence = self.fence()?;
        let runtime = self.clone();
        owned(fence, async move { runtime.cancel_admitted(run_id).await }).await
    }

    fn fence(&self) -> Result<FenceCapture, ExpansionRuntimeError> {
        let fence =
            FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
        fence.with_current_binding(&self.pool, || ())?;
        Ok(fence)
    }

    async fn start_admitted(
        &self,
        caller: Uuid,
        project: Option<Uuid>,
        request: StartExpansion,
        reset: Option<Arc<dyn ClosureEvaluator>>,
        fence: FenceCapture,
    ) -> Result<(ExpansionRun, bool), ExpansionRuntimeError> {
        let parent = request.parent_task_id;
        let project = self
            .pool
            .transaction(None, async |tx| {
                store::task_project(tx, parent, false).await
            })
            .await?
            .filter(|found| project.is_none_or(|expected| expected == *found))
            .ok_or(ExpansionRuntimeError::TaskNotFound)?;
        let admitted = match request.plan_file.as_deref().filter(|path| !path.is_empty()) {
            Some(path) => Some(
                self.compiler
                    .preflight_plan(project, caller, path)
                    .await
                    .map_err(|error| {
                        ExpansionRuntimeError::PlanRefused(
                            plan_file_reason(&error)
                                .unwrap_or("Plan file is unavailable in the registered checkout"),
                        )
                    })?,
            ),
            None => None,
        };
        let repository = if admitted.is_none() {
            self.compiler.preflight_repository(project, caller).await
        } else {
            None
        };

        // The sweep locks the parent and then its runs, the order apply uses. It commits before
        // admission, so that its failures are delivered even when the start is refused later.
        let stale = self
            .pool
            .fenced_transaction(None, async |tx| {
                store::task_project(tx, parent, true)
                    .await?
                    .filter(|locked_project| *locked_project == project)
                    .ok_or(ExpansionRuntimeError::TaskNotFound)?;
                Ok::<_, ExpansionRuntimeError>(
                    expansion_runs::cleanup_stale_runs_in(tx, STALE_MINUTES, Some(parent)).await?,
                )
            })
            .await?;
        for run in stale {
            self.settle(&run).await;
        }

        let (run, worker, subscribers, vacated) = self
            .pool
            .fenced_transaction(None, async |tx| {
                // The reset locks generated tasks before the task itself, as a close does, so it
                // runs before the lock below. A run that will be reused keeps the old output.
                let resets = reset.is_some()
                    && (request.force_new
                        || store::active_run(tx, project, parent).await?.is_none());
                let vacated = if resets {
                    reset_output_in(tx, project, parent).await?
                } else {
                    Vec::new()
                };
                store::task_project(tx, parent, true)
                    .await?
                    .filter(|locked_project| *locked_project == project)
                    .ok_or(ExpansionRuntimeError::TaskNotFound)?;
                let existing = if request.force_new {
                    None
                } else {
                    store::active_run(tx, project, parent).await?
                };
                if reset.is_some() && resets == existing.is_some() {
                    // A run started or ended since the first look. Nothing is kept.
                    return Err(ExpansionRuntimeError::Unavailable);
                }
                let (run, worker) = match existing {
                    Some(run) => (run, None),
                    None => {
                        let run = store::create(
                            tx,
                            project,
                            caller,
                            &request,
                            admitted.as_ref(),
                            repository.as_ref(),
                        )
                        .await?;
                        // Before others see the run, so that no resume starts it early.
                        let worker = self.reserve(run.id);
                        (run, worker)
                    }
                };
                let subscribers = if request.subscribe_caller && run.completion().is_none() {
                    store::subscribe(tx, &run, caller).await?
                } else {
                    Vec::new()
                };
                Ok::<_, ExpansionRuntimeError>((run, worker, subscribers, vacated))
            })
            .await?;

        let Some(worker) = worker else {
            let run = self.refresh_subscription(run.id, &subscribers).await?;
            return Ok((run, true));
        };
        if let Some(evaluator) = reset {
            // Before the worker, which may create tasks under a vacated parent.
            close_vacated(&self.pool, &vacated, evaluator.as_ref()).await;
        }
        self.schedule(worker, caller, fence);
        Ok((run, false))
    }

    async fn refresh_subscription(
        &self,
        id: Uuid,
        subscribers: &[Uuid],
    ) -> Result<ExpansionRun, ExpansionRuntimeError> {
        let run = store::read(&self.pool, id)
            .await?
            .ok_or(ExpansionRuntimeError::RunNotFound)?;
        if run.completion().is_some() && !subscribers.is_empty() {
            self.pool.fenced_transaction(None, async |tx| {
                tx.execute(
                    "DELETE FROM completion_subscribers WHERE completion_id = $1 AND session_id = ANY($2::uuid[])",
                    &[&id, &subscribers],
                ).await?;
                Ok::<_, TransactionError>(())
            }).await?;
        }
        Ok(run)
    }

    async fn resume_admitted(
        &self,
        caller: Uuid,
        id: Uuid,
        fence: FenceCapture,
    ) -> Result<(ExpansionRun, bool), ExpansionRuntimeError> {
        let (run, worker) = self
            .pool
            .fenced_transaction(None, async |tx| {
                let mut run = store::locked_run(tx, id)
                    .await?
                    .ok_or(ExpansionRuntimeError::RunNotFound)?;
                // Reserved under the run's lock and kept until the worker starts. A run whose
                // worker still delivers its failure must not go back to running, because no
                // second worker starts for it.
                let worker = self.reserve(id);
                if worker.is_some()
                    && run.status == ExpansionStatus::Failed
                    && !store::has_prepare(&run)
                {
                    run = store::retry(tx, &run).await?;
                }
                if run.completion().is_none() {
                    store::subscribe(tx, &run, caller).await?;
                }
                Ok::<_, ExpansionRuntimeError>((run, worker))
            })
            .await?;
        let Some(worker) = worker else {
            return Ok((run, true));
        };
        let prepared = store::has_prepare(&run);
        if prepared {
            match self.compiler.recover_prepared(id, fence.clone()).await {
                Ok(Some(recovered)) => {
                    if recovery_settled(&recovered) {
                        self.settle(&recovered.run).await;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    if let Some(failure) = error.downcast_ref::<TransactionError>()
                        && matches!(
                            failure,
                            TransactionError::Stale(_) | TransactionError::Unfenced
                        )
                    {
                        return Err(ExpansionRuntimeError::LeaseUnavailable);
                    }
                    let reason = recovery_reason(&error);
                    tracing::warn!(run_id = %id, reason, "Expansion preparation is pending");
                    return Err(ExpansionRuntimeError::RecoveryPending(reason));
                }
            }
        }
        if run.completion().is_some() && !prepared {
            return Ok((run, false));
        }
        let run = store::read(&self.pool, id)
            .await?
            .ok_or(ExpansionRuntimeError::RunNotFound)?;
        if run.completion().is_none() {
            self.schedule(worker, caller, fence);
        }
        Ok((run, false))
    }

    async fn cancel_admitted(&self, id: Uuid) -> Result<ExpansionRun, ExpansionRuntimeError> {
        // The transaction of this call's cancellation, kept in case the commit reply is lost.
        let mut written = None;
        let result = self
            .pool
            .fenced_transaction(None, async |tx| {
                let run = store::locked_run(tx, id)
                    .await?
                    .ok_or(ExpansionRuntimeError::RunNotFound)?;
                if run.status.is_terminal() {
                    return Ok((run, false));
                }
                let notify = run.completion().is_none();
                let cancelled: ExpansionRun = tx
                    .query_opt_as(
                        "UPDATE expansion_runs SET status = 'cancelled',
                                error = 'Expansion run cancelled by user',
                                completed_at = NOW(), updated_at = NOW()
                         WHERE id = $1 RETURNING *",
                        &[&id],
                    )
                    .await?
                    .ok_or(ExpansionRuntimeError::RunNotFound)?;
                written = Some((store::transaction_id(tx).await?, notify));
                Ok::<_, ExpansionRuntimeError>((cancelled, notify))
            })
            .await;
        let (run, notify) = match result {
            Err(ExpansionRuntimeError::OutcomeUnknown) => {
                let run = store::read(&self.pool, id)
                    .await?
                    .ok_or(ExpansionRuntimeError::RunNotFound)?;
                if !run.status.is_terminal() {
                    return Err(ExpansionRuntimeError::OutcomeUnknown);
                }
                // If this call's own transaction committed, its delivery is still owed. Any other
                // ending belongs to the writer that stored it.
                let notify = match &written {
                    Some((transaction, true)) if run.status == ExpansionStatus::Cancelled => {
                        store::committed(&self.pool, transaction).await?
                    }
                    _ => false,
                };
                (run, notify)
            }
            other => other?,
        };
        if run.status == ExpansionStatus::Cancelled
            && let Some(signal) = self
                .workers
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&id)
        {
            signal.send_replace(true);
        }
        if notify {
            self.settle(&run).await;
        }
        Ok(run)
    }

    /// Takes the place of the run's only worker. `None` while another one has it.
    fn reserve(&self, id: Uuid) -> Option<Worker> {
        let mut workers = self
            .workers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Entry::Vacant(entry) = workers.entry(id) else {
            return None;
        };
        let (signal, cancelled) = watch::channel(false);
        entry.insert(signal);
        Some(Worker {
            workers: Arc::clone(&self.workers),
            id,
            cancelled,
        })
    }

    fn schedule(&self, worker: Worker, caller: Uuid, fence: FenceCapture) {
        let runtime = self.clone();
        tokio::spawn(fence.clone().scope(async move {
            runtime
                .execute(worker.id, caller, fence, worker.cancelled.clone())
                .await;
            drop(worker);
        }));
    }

    async fn execute(
        &self,
        id: Uuid,
        caller: Uuid,
        fence: FenceCapture,
        cancelled: watch::Receiver<bool>,
    ) {
        let run = self.pool.fenced_transaction(None, async |tx| {
            let run = tx.query_opt_as(
                "UPDATE expansion_runs SET status = 'running', started_at = COALESCE(started_at, NOW()),
                    updated_at = NOW() WHERE id = $1 AND status = 'pending' RETURNING *",
                &[&id],
            ).await?;
            match run {
                Some(run) => {
                    let extra = serde_json::json!({});
                    expansion_runs::append_log(tx, id, "info", "Starting expansion compile", extra)
                        .await?;
                    Ok(Some(run))
                }
                None => expansion_runs::get(tx, id).await,
            }
        }).await;
        let Ok(Some(run)) = run else {
            tracing::warn!(run_id = %id, "Expansion worker admission did not commit");
            return;
        };
        if run.completion().is_some() {
            return;
        }
        let compiled = match run.status {
            ExpansionStatus::Running => {
                match self.compiler.compile(id, fence.clone(), cancelled).await {
                    Ok(compiled) => compiled,
                    Err(error)
                        if error
                            .downcast_ref::<TransactionError>()
                            .is_some_and(commit_unknown) =>
                    {
                        let Ok(Some(run)) = store::read(&self.pool, id).await else {
                            return;
                        };
                        run
                    }
                    Err(error) => {
                        self.fail_unprepared(id, &fence, compile_reason(&error), false)
                            .await;
                        return;
                    }
                }
            }
            ExpansionStatus::Compiled => run,
            _ => return,
        };
        if compiled.status != ExpansionStatus::Compiled {
            // The cancellation or stale writer owns delivery.
            return;
        }
        if compiled.completion().is_some() {
            self.settle(&compiled).await;
            return;
        }
        match gobby_tasks::expansion::apply_run(&self.pool, id, Some(caller)).await {
            Ok(applied) => self.settle(&applied).await,
            Err(WriteError::Transaction(error)) if commit_unknown(&error) => {
                if let Ok(Some(run)) = store::read(&self.pool, id).await
                    && run.status == ExpansionStatus::Completed
                {
                    self.settle(&run).await;
                }
            }
            Err(_) => {
                self.fail_unprepared(id, &fence, "Expansion apply failed", true)
                    .await
            }
        }
    }

    async fn fail_unprepared(
        &self,
        id: Uuid,
        fence: &FenceCapture,
        reason: &'static str,
        apply: bool,
    ) {
        if !fence.is_current() || fence.refused() {
            return;
        }
        let result = self
            .pool
            .fenced_transaction(None, async |tx| {
                tx.query_opt_as(
                    "UPDATE expansion_runs SET status = 'failed', error = $2,
                    completed_at = NOW(), updated_at = NOW()
                 WHERE id = $1 AND (status = 'running' OR ($3 AND status = 'compiled'))
                   AND NOT COALESCE(checkpoints_json ? 'compile_prepare', false) RETURNING *",
                    &[&id, &reason, &apply],
                )
                .await
            })
            .await;
        if let Ok(Some(run)) = result {
            self.settle(&run).await;
        }
    }

    async fn settle(&self, run: &ExpansionRun) {
        let Some(result) = run.completion() else {
            return;
        };
        let Some(fence) = FenceCapture::current_for(&self.pool) else {
            return;
        };
        if fence
            .with_current_binding(&self.pool, || self.waiter.notify(run.id, &result))
            .is_ok()
            && let Some(result) = result.as_object()
        {
            self.completions.deliver(run.id, result, "").await;
        }
    }
}

/// Runs an accepted call in a task of its own. A caller that goes away can then not end it
/// between its commit and what must follow: the close of vacated parents, the worker, the notice.
async fn owned<T: Send + 'static>(
    fence: FenceCapture,
    call: impl Future<Output = Result<T, ExpansionRuntimeError>> + Send + 'static,
) -> Result<T, ExpansionRuntimeError> {
    tokio::spawn(fence.scope(call))
        .await
        .unwrap_or(Err(ExpansionRuntimeError::OutcomeUnknown))
}

/// The place of a run's only worker, free again once this is dropped.
struct Worker {
    workers: Arc<Mutex<HashMap<Uuid, watch::Sender<bool>>>>,
    id: Uuid,
    cancelled: watch::Receiver<bool>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.workers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.id);
    }
}

fn commit_unknown(error: &TransactionError) -> bool {
    matches!(
        error,
        TransactionError::IndeterminateCommit(_) | TransactionError::IndeterminateCommitTimeout
    )
}

fn compile_reason(error: &CompileError) -> &'static str {
    if error.is::<CheckoutBusy>() {
        CHECKOUT_BUSY
    } else if error.to_string() == MODEL_CONTEXT {
        MODEL_CONTEXT
    } else if error.is::<AdmittedCheckoutUnavailable>() {
        "Admitted plan checkout is unavailable or changed"
    } else {
        plan_file_reason(error).unwrap_or("Expansion compilation failed")
    }
}

fn plan_file_reason(error: &CompileError) -> Option<&'static str> {
    match error.downcast_ref::<FileError>()? {
        FileError::Symlink => Some("Plan file path contains a symlink"),
        FileError::Outside => Some("Plan file is outside the project plan folder"),
        FileError::Missing(_) => Some("Plan file not found"),
        FileError::Limit => Some("Plan file exceeds the configured byte limit"),
        FileError::Metadata(MetadataRefusal::PendingRecovery) => {
            Some("Project metadata recovery is pending")
        }
        _ => None,
    }
}

pub(crate) fn recovery_reason(error: &CompileError) -> &'static str {
    if error.is::<CheckoutBusy>() {
        return CHECKOUT_BUSY;
    }
    match error.to_string().as_str() {
        "prepared checkout is no longer registered" => "prepared checkout is no longer registered",
        "prepared checkout registry root is invalid" => {
            "prepared checkout registry root is invalid"
        }
        "prepared checkout root is unavailable" => "prepared checkout root is unavailable",
        "prepared checkout root changed" => "prepared checkout root changed",
        "prepared checkout could not be safely opened" => {
            "prepared checkout could not be safely opened"
        }
        "invalid compile preparation or missing prepared checkout binding" => {
            "invalid compile preparation or missing prepared checkout binding"
        }
        _ => "prepared expansion could not be recovered",
    }
}

pub(crate) fn recovery_settled(recovered: &RecoveredPrepare) -> bool {
    !recovered.previous_status.is_terminal()
        && recovered.previous_status != ExpansionStatus::Compiled
        && recovered.run.completion().is_some()
}
