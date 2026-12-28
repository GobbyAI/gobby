//! Run control over the pipeline executor: run, resume, cancel and fail.
//!
//! Mirrors `src/gobby/mcp_proxy/tools/workflows/_pipeline_execution.py` and the completion
//! subscription of `_pipelines.py:304-353`. Runs go on in the background. A reply is Python's
//! reply object; an `Err` is a storage fault Python would raise.
//!
//! Two recorded differences. Every failed run resumes alike, so `runbook_resume_refused` does not
//! exist here. The caller is subscribed before the run starts, so a run that ends at once still
//! finds its subscriber.
//!
//! Starting, continuing and cancelling one execution take turns, so a cancel never overlaps the
//! moment a run is claimed and put on the list.
//!
//! Nothing here is wired into the daemon yet.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_runtime::pystr;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as TurnMutex, OwnedMutexGuard, oneshot, watch};
use tokio::task::AbortHandle;
use uuid::Uuid;

use crate::executions::{
    CompletionSubscriberStore, CreateExecution, ExecutionStatus, ExecutionStore, PipelineExecution,
    StepStatus, StepUpdate, check_lease,
};
use crate::executor::{
    Approved, BoxFuture, CompletionDelivery, ExecError, ExecuteRequest, Executor, PipelineLoader,
    PipelineSessions, execution_missing, python_json, token_refused,
};
use crate::model;
use crate::render::input_refusal;

/// An agent run a cancel would stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildRun {
    pub id: Uuid,
    pub machine_id: Uuid,
}

/// What run control needs from the session and agent families.
pub trait RunHost: Send + Sync {
    /// The session's ancestors from the root, ending with the session itself.
    fn lineage(&self, session_id: Uuid) -> BoxFuture<'_, Result<Vec<Uuid>, String>>;

    /// The machine a session belongs to, or `None` when the session does not exist.
    fn session_machine(&self, session_id: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, String>>;

    /// The running and pending agent runs a session spawned.
    fn child_runs(&self, session_id: Uuid) -> BoxFuture<'_, Result<Vec<ChildRun>, String>>;

    /// Kills one agent run. `Ok` also when it had already ended.
    fn kill(&self, run_id: Uuid) -> BoxFuture<'_, Result<(), String>>;
}

/// The bound caller of a cancel.
pub trait MachineOwner: Send + Sync {
    /// `Err` holds the refusal code: `machine_not_owned` or `machine_not_found`.
    fn require_owned(&self, machine_id: Uuid) -> BoxFuture<'_, Result<(), &'static str>>;
}

/// A launch of one pipeline by name.
pub struct RunRequest {
    pub name: String,
    pub inputs: Map<String, Value>,
    pub project_id: Uuid,
    pub session_id: Option<Uuid>,
    /// Kept on the row and added to the completion notice.
    pub continuation_prompt: Option<String>,
    pub launcher: LauncherScope,
}

/// A refusal or failure before the execution starts.
#[derive(Debug)]
pub enum RunStartError {
    Missing(String),
    Disabled(String),
    Definition { name: String, error: String },
    Inputs(String),
    Storage(DomainError),
}

impl fmt::Display for RunStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(name) => write!(f, "Pipeline '{name}' not found"),
            Self::Disabled(name) => write!(f, "Pipeline '{name}' is disabled"),
            Self::Definition { name, error } => write!(f, "Invalid pipeline '{name}': {error}"),
            Self::Inputs(error) => f.write_str(error),
            Self::Storage(error) => write!(f, "Failed to create execution record: {error}"),
        }
    }
}

type RunResult = Result<PipelineExecution, ExecError>;

/// A resume of one failed execution.
pub struct ResumeRequest {
    pub execution_id: Uuid,
    pub project_id: Uuid,
    /// The session that resumes; the execution's own when `None`.
    pub session_id: Option<Uuid>,
    /// The step to resume from; the first failed one when `None`.
    pub from_step: Option<String>,
    pub launcher: LauncherScope,
}

/// The collaborators of [`RunControl`].
pub struct RunPorts {
    pub machine_id: Uuid,
    pub executor: Executor,
    pub loader: Arc<dyn PipelineLoader>,
    pub sessions: Arc<dyn PipelineSessions>,
    pub delivery: Arc<dyn CompletionDelivery>,
    pub host: Arc<dyn RunHost>,
}

/// A run in progress: how to stop it, and a channel that closes once it is gone.
#[derive(Clone)]
struct Run {
    task: AbortHandle,
    ended: watch::Receiver<()>,
}

impl Run {
    async fn gone(mut self) {
        while self.ended.changed().await.is_ok() {}
    }
}

/// The runs in progress, by execution.
type Active = Arc<Mutex<HashMap<Uuid, Run>>>;

/// One lock per execution that is being started, continued or cancelled.
type Turns = Mutex<HashMap<Uuid, Weak<TurnMutex<()>>>>;

/// Starts, resumes and cancels pipeline runs, and owns the ones it started.
pub struct RunControl {
    pool: Arc<Pool>,
    lease: Option<FenceCapture>,
    store: Arc<ExecutionStore>,
    subscribers: CompletionSubscriberStore,
    executor: Arc<Executor>,
    loader: Arc<dyn PipelineLoader>,
    sessions: Arc<dyn PipelineSessions>,
    delivery: Arc<dyn CompletionDelivery>,
    host: Arc<dyn RunHost>,
    active: Active,
    turns: Turns,
}

impl fmt::Debug for RunControl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("RunControl").finish_non_exhaustive()
    }
}

/// The reply of the `fail_pipeline` guard tool: the step that calls it fails with `message`.
pub fn fail(message: &str) -> Value {
    refused(message)
}

fn refused(error: impl Into<String>) -> Value {
    json!({"success": false, "error": error.into()})
}

fn terminal(status: ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
    )
}

fn already_ended(status: ExecutionStatus) -> Value {
    refused(format!(
        "Pipeline already in a terminal state (current status: {})",
        status.as_str()
    ))
}

fn internal(error: String) -> DomainError {
    DomainError::new(DomainErrorClass::Internal, error)
}

fn lock(active: &Active) -> MutexGuard<'_, HashMap<Uuid, Run>> {
    active.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes an ended run off the list, unless a later run of the same execution replaced it, and
/// then reports it gone. Both happen under the list's lock.
struct Leave {
    active: Active,
    execution_id: Uuid,
    running: Option<watch::Sender<()>>,
}

impl Drop for Leave {
    fn drop(&mut self) {
        let mut active = lock(&self.active);
        let own = active
            .get(&self.execution_id)
            .is_some_and(|run| Some(run.task.id()) == tokio::task::try_id());
        if own {
            active.remove(&self.execution_id);
        }
        self.running.take();
    }
}

impl RunControl {
    pub fn new(pool: Arc<Pool>, ports: RunPorts) -> Self {
        Self::with_lease(pool, ports, None)
    }

    /// Binds a composed runtime to the authority under which it was constructed.
    pub fn new_bound(pool: Arc<Pool>, ports: RunPorts) -> Self {
        let lease = pool.effective_capture();
        Self::with_lease(pool, ports, Some(lease))
    }

    fn with_lease(pool: Arc<Pool>, ports: RunPorts, lease: Option<FenceCapture>) -> Self {
        Self {
            store: Arc::new(
                ExecutionStore::new(Arc::clone(&pool), None).on_machine(ports.machine_id),
            ),
            subscribers: CompletionSubscriberStore::new(Arc::clone(&pool)),
            lease,
            pool,
            executor: Arc::new(ports.executor.for_runtime(ports.machine_id)),
            loader: ports.loader,
            sessions: ports.sessions,
            delivery: ports.delivery,
            host: ports.host,
            active: Active::default(),
            turns: Turns::default(),
        }
    }

    /// Starts a pipeline and answers at once with its execution id.
    pub async fn run(&self, request: RunRequest) -> Result<Value, DomainError> {
        let name = request.name.clone();
        match self.run_background(request).await {
            Ok(id) => Ok(json!({
                "success": true,
                "status": "running",
                "execution_id": id.to_string(),
                "message": format!(
                    "Pipeline '{name}' started. You will be notified when it completes."
                ),
            })),
            Err(error) => Ok(refused(error.to_string())),
        }
    }

    /// Starts a tracked execution and returns its ID before the steps finish.
    pub async fn run_background(&self, request: RunRequest) -> Result<Uuid, RunStartError> {
        self.launch(request, None).await
    }

    /// Waits for a tracked execution. Dropping the waiter leaves the execution running.
    /// The outer result is admission and the inner result is execution.
    pub async fn run_foreground(&self, request: RunRequest) -> Result<RunResult, RunStartError> {
        let (reply, finished) = oneshot::channel();
        let id = self.launch(request, Some(reply)).await?;
        Ok(self.wait_for_run(id, finished).await)
    }

    async fn launch(
        &self,
        request: RunRequest,
        reply: Option<oneshot::Sender<RunResult>>,
    ) -> Result<Uuid, RunStartError> {
        self.run_lease()
            .map_err(RunStartError::Storage)?
            .scope(self.launch_bound(request, reply))
            .await
    }

    async fn launch_bound(
        &self,
        request: RunRequest,
        reply: Option<oneshot::Sender<RunResult>>,
    ) -> Result<Uuid, RunStartError> {
        let RunRequest {
            name,
            inputs,
            project_id,
            session_id,
            continuation_prompt,
            launcher,
        } = request;
        let pipeline = self.enabled(&name, project_id).await?;
        if let Some(refusal) = input_refusal(&pipeline, &inputs) {
            return Err(RunStartError::Inputs(refusal));
        }
        let execution = self
            .store
            .launch_execution(
                CreateExecution {
                    pipeline_name: name,
                    inputs_json: Some(python_json(&Value::Object(inputs.clone()))),
                    session_id,
                    continuation_prompt,
                    definition_json: Some(python_json(&pipeline)),
                    project_id: Some(project_id),
                    ..CreateExecution::default()
                },
                &launcher,
            )
            .await
            .map_err(RunStartError::Storage)?;
        // A cancel that came before this turn has settled the row, and the run then claims nothing.
        let _turn = self.turn(execution.id).await;
        self.store
            .check_run_lease()
            .map_err(RunStartError::Storage)?;
        self.store_subscription(execution.id, session_id).await;
        self.store
            .check_run_lease()
            .map_err(RunStartError::Storage)?;
        let mut request = ExecuteRequest::new(pipeline, inputs, project_id, launcher);
        request.session_id = session_id;
        self.execute(execution.id, request, reply);
        Ok(execution.id)
    }

    /// Attempts to recover an approved run left undispatched before daemon startup.
    pub async fn recover_approved(
        &self,
        _execution_id: Uuid,
        _created_before: DateTime<Utc>,
    ) -> Result<bool, DomainError> {
        Ok(false)
    }

    /// Resumes a failed execution from its failure point, on the definition it was launched with.
    /// The current definition decides only whether the pipeline still exists and is enabled.
    pub async fn resume(&self, request: ResumeRequest) -> Result<Value, DomainError> {
        self.run_lease()?.scope(self.resume_bound(request)).await
    }

    async fn resume_bound(&self, request: ResumeRequest) -> Result<Value, DomainError> {
        let id = request.execution_id;
        // Held until the run is on the list, so a cancel meets either a failed row or a listed run.
        let _turn = self.turn(id).await;
        // Another project's run reads as missing.
        let found = self.store.get_execution(id).await?;
        let Some(execution) = found.filter(|row| row.project_id == request.project_id) else {
            return Ok(refused(format!("Execution '{id}' not found")));
        };
        if execution.status != ExecutionStatus::Failed {
            return Ok(refused(format!(
                "Only failed pipelines can be resumed (current status: {})",
                execution.status.as_str()
            )));
        }
        let name = execution.pipeline_name;
        if let Err(error) = self.enabled(&name, execution.project_id).await {
            return Ok(refused(error.to_string()));
        }
        let Some(pipeline) = execution
            .definition_json
            .and_then(|snapshot| model::normalize(snapshot).ok())
        else {
            return Ok(json!({
                "success": false,
                "error_code": "definition_snapshot_unusable",
                "error": format!("Execution '{id}' has no usable definition snapshot"),
            }));
        };
        let steps = self.store.get_steps_for_execution(id).await?;
        let from = match request.from_step {
            Some(step) if steps.iter().any(|row| row.step_id == step) => step,
            Some(step) => {
                let known: Vec<String> =
                    steps.iter().map(|row| pystr::repr(&row.step_id)).collect();
                return Ok(refused(format!(
                    "Step '{step}' not found. Available: [{}]",
                    known.join(", ")
                )));
            }
            // A completed or skipped step that carries an error counts as the failure point.
            None => match steps.into_iter().find(|row| match row.status {
                StepStatus::Failed => true,
                StepStatus::Completed | StepStatus::Skipped => {
                    row.error.as_deref().is_some_and(|error| !error.is_empty())
                }
                _ => false,
            }) {
                Some(row) => row.step_id,
                None => return Ok(refused("No failed or errored step found to resume from")),
            },
        };
        let inputs = match execution.inputs_json {
            Some(Value::Object(inputs)) => inputs,
            _ => Map::new(),
        };
        // Another daemon may have read the run as failed too. Only the one that claims it goes on.
        let scoped_store = self.store.for_project(Some(execution.project_id));
        let original = match scoped_store.claim_failed_with_launcher(id).await {
            Ok(Some((_, Some(original)))) => original,
            Ok(Some((_, None))) => unreachable!("RunControl has a local machine"),
            Ok(None) => {
                return Ok(refused(format!(
                    "Execution '{id}' is already being resumed or is no longer failed"
                )));
            }
            Err(error) if crate::executions::launch_scope::is_unavailable(&error) => {
                use crate::executions::launch_scope::{CODE, MESSAGE};
                return Ok(json!({"success": false, "error_code": CODE, "error": MESSAGE}));
            }
            Err(error) => return Err(error),
        };
        let reset = match self.store.reset_steps_from(id, &from).await {
            Ok(reset) => reset,
            Err(error) => {
                self.store
                    .update_execution_status(id, ExecutionStatus::Failed, None, None)
                    .await?;
                return Err(error);
            }
        };
        self.store.check_run_lease()?;
        self.store_subscription(id, request.session_id).await;
        self.store.check_run_lease()?;
        let mut execute = ExecuteRequest::new(pipeline, inputs, execution.project_id, original);
        execute.session_id = execution.session_id;
        self.execute(id, execute, None);
        Ok(json!({
            "success": true,
            "status": "resuming",
            "execution_id": id.to_string(),
            "reset_from_step": from,
            "steps_reset": reset,
            "message": format!(
                "Pipeline '{name}' resuming from step '{from}' ({reset} step(s) reset). You will \
                 be notified when it completes."
            ),
        }))
    }

    /// Approves the step holding `token` and answers when its run ended or waits again, as
    /// [`Executor::approve`] does. The run goes on in the background like any other, so a cancel
    /// can stop it; a stopped run answers its current row.
    pub async fn approve(
        &self,
        token: &str,
        approved_by: Option<&str>,
        launcher: LauncherScope,
    ) -> Result<PipelineExecution, ExecError> {
        self.run_lease()?
            .scope(self.approve_bound(token, approved_by, launcher))
            .await
    }

    async fn approve_bound(
        &self,
        token: &str,
        approved_by: Option<&str>,
        launcher: LauncherScope,
    ) -> RunResult {
        let Some(step) = self.store.get_step_by_approval_token(token).await? else {
            return Err(token_refused(token));
        };
        let id = step.execution_id;
        let finished = {
            let _turn = self.turn(id).await;
            let store = self.decision_store(id, token).await?;
            let admitted = self
                .executor
                .admit_approval(&store, token, approved_by, launcher)
                .await?;
            let request = match admitted {
                Approved::Continue(request) => *request,
                Approved::Settled(execution) => return Ok(*execution),
            };
            self.store.check_run_lease()?;
            let executor = Arc::clone(&self.executor);
            let (reply, finished) = oneshot::channel();
            self.start(id, async move {
                let _ = reply.send(executor.continue_approved(request).await);
            });
            finished
        };
        self.wait_for_run(id, finished).await
    }

    /// Rejects a waiting approval under the same execution turn as approve and cancel.
    pub(crate) async fn reject(&self, token: &str, rejected_by: &str) -> RunResult {
        self.run_lease()?
            .scope(self.reject_bound(token, rejected_by))
            .await
    }

    async fn reject_bound(&self, token: &str, rejected_by: &str) -> RunResult {
        let Some(step) = self.store.get_step_by_approval_token(token).await? else {
            return Err(token_refused(token));
        };
        let _turn = self.turn(step.execution_id).await;
        let store = self.decision_store(step.execution_id, token).await?;
        self.executor
            .reject_in(&store, token, Some(rejected_by))
            .await
    }

    async fn decision_store(&self, id: Uuid, token: &str) -> Result<ExecutionStore, ExecError> {
        let execution = self
            .store
            .get_execution(id)
            .await?
            .ok_or_else(|| token_refused(token))?;
        // The consume statement rechecks this project against the locked execution and step.
        Ok(self.store.for_project(Some(execution.project_id)))
    }

    async fn wait_for_run(&self, id: Uuid, finished: oneshot::Receiver<RunResult>) -> RunResult {
        if let Ok(result) = finished.await {
            return result;
        }
        // The run was stopped. A cancel holds the turn until it has settled the row.
        let _turn = self.turn(id).await;
        self.store
            .get_execution(id)
            .await?
            .ok_or_else(|| execution_missing(id))
    }

    /// Cancels an execution and kills the agents it spawned. A bound caller that does not own the
    /// execution and every agent listed before the stop is refused before anything changes. The
    /// reply says what the cancel left behind; agents of other owners are only counted.
    pub async fn cancel(
        &self,
        execution_id: Uuid,
        caller: Option<&dyn MachineOwner>,
    ) -> Result<Value, DomainError> {
        let lease = match self.run_lease() {
            Ok(lease) => lease,
            Err(error) => return Ok(refused(error.to_string())),
        };
        lease.scope(self.cancel_bound(execution_id, caller)).await
    }

    async fn cancel_bound(
        &self,
        execution_id: Uuid,
        caller: Option<&dyn MachineOwner>,
    ) -> Result<Value, DomainError> {
        // A run never holds its own turn, so it can be joined below while this one is held.
        let _turn = self.turn(execution_id).await;
        let Some(execution) = self.store.get_execution(execution_id).await? else {
            return Ok(refused(format!("Execution '{execution_id}' not found")));
        };
        if terminal(execution.status) {
            return Ok(already_ended(execution.status));
        }
        let (child, mut agents) = match self.targets(execution_id).await {
            Ok(targets) => targets,
            Err(error) if caller.is_some() => return Err(internal(error)),
            Err(_) => (None, Vec::new()),
        };
        if let Some(caller) = caller {
            let owned = self
                .require_owned(caller, execution.session_id, child, &agents)
                .await?;
            if let Err(code) = owned {
                return Ok(json!({
                    "success": false,
                    "error": format!("Pipeline cancel refused: {code}"),
                    "error_code": code,
                }));
            }
        }

        // The run is gone before its rows are written, so it cannot write over the cancel.
        if let Err(error) = self.store.check_run_lease() {
            return Ok(refused(error.to_string()));
        }
        self.drop_run(execution_id).await;
        // Best effort, as in Python: the execution's own status decides.
        if let Ok(steps) = self.store.get_steps_for_execution(execution_id).await {
            for step in steps {
                if matches!(step.status, StepStatus::Running | StepStatus::Pending) {
                    let update = StepUpdate {
                        status: Some(StepStatus::Cancelled),
                        ..StepUpdate::default()
                    };
                    let _ = self.store.update_step_execution(step.id, update).await;
                }
            }
        }
        match self
            .store
            .update_execution_status(execution_id, ExecutionStatus::Cancelled, None, None)
            .await
        {
            Ok(Some(_)) => {}
            // The run ended first. Dropping it may have cut off its notice.
            Ok(None) => {
                self.deliver_if_ended(execution_id).await?;
                let status = self
                    .store
                    .get_execution(execution_id)
                    .await?
                    .map_or(execution.status, |row| row.status);
                return Ok(already_ended(status));
            }
            Err(error) => {
                return Ok(refused(format!(
                    "Failed to update execution status: {error}"
                )));
            }
        }
        // Read again: the run may have registered its child session, or spawned an agent, after the
        // first read. It is too late to refuse, so what the caller does not own is left alone.
        let mut not_owned = 0_usize;
        let mut left_open = false;
        if let Ok(Some(session)) = self.child_session(execution_id).await {
            for late in self.host.child_runs(session).await.unwrap_or_default() {
                if agents.iter().any(|agent| agent.id == late.id) {
                    continue;
                }
                match caller {
                    Some(caller) if caller.require_owned(late.machine_id).await.is_err() => {
                        not_owned += 1;
                    }
                    _ => agents.push(late),
                }
            }
            let owned = match caller {
                // A session of the first read has passed the check above.
                Some(caller) if child != Some(session) => self.owns_session(caller, session).await,
                _ => true,
            };
            left_open = !owned || self.sessions.close(session).await.is_err();
        }
        let mut not_killed = Vec::new();
        for agent in agents {
            self.store.check_run_lease()?;
            if self.host.kill(agent.id).await.is_err() {
                not_killed.push(agent.id.to_string());
            }
        }
        let mut reply = json!({
            "success": true,
            "status": "cancelled",
            "execution_id": execution_id.to_string(),
            "message": format!(
                "Pipeline '{}' execution {} has been cancelled.",
                execution.pipeline_name,
                &execution_id.to_string()[..8]
            ),
        });
        if not_owned > 0 {
            reply["agents_not_owned"] = json!(not_owned);
        }
        if !not_killed.is_empty() {
            reply["agents_not_killed"] = json!(not_killed);
        }
        if left_open {
            reply["session_left_open"] = json!(true);
        }
        Ok(reply)
    }

    /// Subscribes a session and its ancestors to an execution's completion. An execution that
    /// ended before the subscription was stored is delivered now.
    pub async fn subscribe(&self, execution_id: Uuid, session_id: Uuid) -> Result<(), DomainError> {
        self.add_subscribers(execution_id, session_id).await?;
        self.deliver_if_ended(execution_id).await
    }

    /// Whether a run this control started is still going.
    pub fn is_active(&self, execution_id: Uuid) -> bool {
        lock(&self.active)
            .get(&execution_id)
            .is_some_and(|run| run.ended.has_changed().is_ok())
    }

    /// Drops every run this control started, and returns when none is left. Their rows stay as
    /// they are for restart recovery.
    pub async fn stop(&self) {
        let runs: Vec<Run> = lock(&self.active).values().cloned().collect();
        for run in &runs {
            run.task.abort();
        }
        for run in runs {
            run.gone().await;
        }
    }

    /// Waits for the execution's turn. Its holder is the only one to start, continue or cancel
    /// that execution through this control.
    async fn turn(&self, execution_id: Uuid) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
            turns.retain(|_, turn| turn.strong_count() > 0);
            let live = turns.get(&execution_id).and_then(Weak::upgrade);
            live.unwrap_or_else(|| {
                let turn = Arc::new(TurnMutex::new(()));
                turns.insert(execution_id, Arc::downgrade(&turn));
                turn
            })
        };
        turn.lock_owned().await
    }

    /// The current definition of an enabled pipeline, or the refusal.
    async fn enabled(&self, name: &str, project_id: Uuid) -> Result<Value, RunStartError> {
        match self.loader.load_pipeline(name, project_id).await {
            Err(error) => Err(RunStartError::Definition {
                name: name.to_owned(),
                error,
            }),
            Ok(None) => Err(RunStartError::Missing(name.to_owned())),
            Ok(Some(pipeline)) if pipeline["enabled"] == false => {
                Err(RunStartError::Disabled(name.to_owned()))
            }
            Ok(Some(pipeline)) => Ok(pipeline),
        }
    }

    /// Starts a stored execution, and records a failure the executor left open.
    fn execute(
        &self,
        execution_id: Uuid,
        mut request: ExecuteRequest,
        reply: Option<oneshot::Sender<RunResult>>,
    ) {
        request.execution_id = Some(execution_id);
        let (executor, store) = (Arc::clone(&self.executor), Arc::clone(&self.store));
        self.start(execution_id, async move {
            let result = executor.execute(request).await;
            if let Err(error) = &result
                && !matches!(error, ExecError::ApprovalRequired(_))
                && !FenceCapture::current_refused()
                && store.check_run_lease().is_ok()
            {
                fail_unfinished(&store, execution_id, &error.to_string()).await;
            }
            if let Some(reply) = reply {
                let _ = reply.send(result);
            }
        });
    }

    /// Runs `work` in the background and on the list, under the lease it was admitted with: after
    /// that lease is lost its writes are refused, even when this daemon holds a later one. The
    /// caller holds the execution's turn.
    fn start(&self, execution_id: Uuid, work: impl Future<Output = ()> + Send + 'static) {
        let (running, ended) = watch::channel(());
        // Made outside the task, so a run dropped before its first poll is reported gone too.
        let leave = Leave {
            active: Arc::clone(&self.active),
            execution_id,
            running: Some(running),
        };
        let work = async move {
            let _leave = leave;
            work.await;
        };
        let fence = self.pool.effective_capture();
        let task = tokio::spawn(fence.scope(work)).abort_handle();
        // Not locked across the spawn: a runtime that is shutting down drops the run in it.
        let mut active = lock(&self.active);
        if ended.has_changed().is_ok() {
            active.insert(execution_id, Run { task, ended });
        }
    }

    fn run_lease(&self) -> Result<FenceCapture, DomainError> {
        let lease = self.pool.effective_capture();
        check_lease(&self.pool, &lease)?;
        if let Some(bound) = &self.lease {
            check_lease(&self.pool, bound)?;
        }
        Ok(lease)
    }

    /// Drops an execution's run and waits until it is gone. A step that cancels its own run is
    /// inside that run: it is left to finish its call, after which the executor reads the
    /// cancelled row and stops.
    async fn drop_run(&self, execution_id: Uuid) {
        let run = lock(&self.active).get(&execution_id).cloned();
        if let Some(run) = run.filter(|run| Some(run.task.id()) != tokio::task::try_id()) {
            run.task.abort();
            run.gone().await;
        }
    }

    async fn owns_session(&self, caller: &dyn MachineOwner, session_id: Uuid) -> bool {
        match self.host.session_machine(session_id).await {
            Ok(Some(machine)) => caller.require_owned(machine).await.is_ok(),
            _ => false,
        }
    }

    async fn child_session(&self, execution_id: Uuid) -> Result<Option<Uuid>, String> {
        let external_id = format!("pipeline-{execution_id}");
        let found = self
            .sessions
            .find_active_by_external_id(&external_id, "pipeline")
            .await?;
        Ok(found.map(|session| session.id))
    }

    /// The execution's child session and the runs it spawned, read without a write. Never the
    /// caller's runs: an early cancel can find the caller on the execution row.
    async fn targets(&self, execution_id: Uuid) -> Result<(Option<Uuid>, Vec<ChildRun>), String> {
        match self.child_session(execution_id).await? {
            None => Ok((None, Vec::new())),
            Some(child) => Ok((Some(child), self.host.child_runs(child).await?)),
        }
    }

    async fn require_owned(
        &self,
        caller: &dyn MachineOwner,
        launcher: Option<Uuid>,
        child: Option<Uuid>,
        agents: &[ChildRun],
    ) -> Result<Result<(), &'static str>, DomainError> {
        let Some(launcher) = launcher else {
            return Ok(Err("machine_not_found"));
        };
        let mut machines = Vec::with_capacity(agents.len() + 2);
        for session in std::iter::once(launcher).chain(child) {
            match self.host.session_machine(session).await.map_err(internal)? {
                Some(machine) => machines.push(machine),
                None => return Ok(Err("machine_not_found")),
            }
        }
        machines.extend(agents.iter().map(|agent| agent.machine_id));
        for machine in machines {
            if let Err(code) = caller.require_owned(machine).await {
                return Ok(Err(code));
            }
        }
        Ok(Ok(()))
    }

    async fn add_subscribers(
        &self,
        execution_id: Uuid,
        session_id: Uuid,
    ) -> Result<(), DomainError> {
        let mut sessions = self.host.lineage(session_id).await.unwrap_or_default();
        if !sessions.contains(&session_id) {
            sessions.push(session_id);
        }
        self.subscribers
            .add_completion_subscribers(execution_id, &sessions)
            .await?;
        Ok(())
    }

    /// Subscribes the caller of a run that has not started yet. As in Python, a run goes on
    /// without its notice when the subscription cannot be stored.
    async fn store_subscription(&self, execution_id: Uuid, session_id: Option<Uuid>) {
        if let Some(session_id) = session_id {
            let _ = self.add_subscribers(execution_id, session_id).await;
        }
    }

    /// Delivers an ended execution to the subscribers it still has. One that its run already
    /// served is no longer subscribed, and a notice is stored once however often it is written.
    async fn deliver_if_ended(&self, execution_id: Uuid) -> Result<(), DomainError> {
        let Some(row) = self.store.get_execution(execution_id).await? else {
            return Ok(());
        };
        if !terminal(row.status)
            || self
                .subscribers
                .get_completion_subscribers(execution_id)
                .await?
                .is_empty()
        {
            return Ok(());
        }
        let completed = row.status == ExecutionStatus::Completed;
        let outputs = row.outputs_json.as_ref().and_then(Value::as_object);
        let error = row.failure_error.as_deref().or_else(|| {
            outputs
                .and_then(|outputs| outputs.get("error"))
                .and_then(Value::as_str)
        });
        self.delivery
            .notify_completion(
                execution_id,
                row.status.as_str(),
                &row.pipeline_name,
                outputs.filter(|_| completed),
                error.filter(|_| !completed),
            )
            .await;
        Ok(())
    }
}

/// Marks a run failed whose executor refused it before it could mark it itself. Best effort:
/// what stays running is left to restart recovery.
async fn fail_unfinished(store: &ExecutionStore, execution_id: Uuid, error: &str) {
    let Ok(Some(row)) = store.get_execution(execution_id).await else {
        return;
    };
    if terminal(row.status) {
        return;
    }
    for step in store
        .get_steps_for_execution(execution_id)
        .await
        .unwrap_or_default()
    {
        if step.status == StepStatus::Running {
            let update = StepUpdate {
                status: Some(StepStatus::Failed),
                error: Some(error),
                ..StepUpdate::default()
            };
            let _ = store.update_step_execution(step.id, update).await;
        }
    }
    let outputs = python_json(&json!({"error": error}));
    let _ = store
        .fail_execution(execution_id, Some(&outputs), error)
        .await;
}
