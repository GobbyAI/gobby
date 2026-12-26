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
//! Nothing here is wired into the daemon yet.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::Pool;
use gobby_runtime::pystr;
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::executions::{
    CompletionSubscriberStore, CreateExecution, ExecutionStatus, ExecutionStore, StepStatus,
    StepUpdate,
};
use crate::executor::{
    BoxFuture, CompletionDelivery, ExecError, ExecuteRequest, Executor, PipelineLoader,
    PipelineSessions, python_json,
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

    /// Kills one agent run.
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
    pub executor: Executor,
    pub loader: Arc<dyn PipelineLoader>,
    pub sessions: Arc<dyn PipelineSessions>,
    pub delivery: Arc<dyn CompletionDelivery>,
    pub host: Arc<dyn RunHost>,
}

/// The runs in progress, by execution.
type Active = Arc<Mutex<HashMap<Uuid, JoinHandle<()>>>>;

/// Starts, resumes and cancels pipeline runs, and owns the ones it started.
pub struct RunControl {
    pool: Arc<Pool>,
    store: Arc<ExecutionStore>,
    subscribers: CompletionSubscriberStore,
    executor: Arc<Executor>,
    loader: Arc<dyn PipelineLoader>,
    sessions: Arc<dyn PipelineSessions>,
    delivery: Arc<dyn CompletionDelivery>,
    host: Arc<dyn RunHost>,
    active: Active,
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

fn lock(active: &Active) -> MutexGuard<'_, HashMap<Uuid, JoinHandle<()>>> {
    active.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes an ended run off the list, unless a later run of the same execution replaced it.
struct Leave {
    active: Active,
    execution_id: Uuid,
}

impl Drop for Leave {
    fn drop(&mut self) {
        let mut active = lock(&self.active);
        let own = active
            .get(&self.execution_id)
            .is_some_and(|run| Some(run.id()) == tokio::task::try_id());
        if own {
            active.remove(&self.execution_id);
        }
    }
}

impl RunControl {
    pub fn new(pool: Arc<Pool>, ports: RunPorts) -> Self {
        Self {
            store: Arc::new(ExecutionStore::new(Arc::clone(&pool), None)),
            subscribers: CompletionSubscriberStore::new(Arc::clone(&pool)),
            pool,
            executor: Arc::new(ports.executor),
            loader: ports.loader,
            sessions: ports.sessions,
            delivery: ports.delivery,
            host: ports.host,
            active: Active::default(),
        }
    }

    /// Starts a pipeline and answers at once with its execution id.
    pub async fn run(&self, request: RunRequest) -> Result<Value, DomainError> {
        let RunRequest {
            name,
            inputs,
            project_id,
            session_id,
            continuation_prompt,
            launcher,
        } = request;
        let pipeline = match self.enabled(&name, project_id).await {
            Ok(pipeline) => pipeline,
            Err(reply) => return Ok(reply),
        };
        if let Some(refusal) = input_refusal(&pipeline, &inputs) {
            return Ok(refused(refusal));
        }
        let created = self
            .store
            .create_execution(CreateExecution {
                pipeline_name: name.clone(),
                inputs_json: Some(python_json(&Value::Object(inputs.clone()))),
                session_id,
                continuation_prompt,
                definition_json: Some(python_json(&pipeline)),
                project_id: Some(project_id),
                ..CreateExecution::default()
            })
            .await;
        let execution = match created {
            Ok(execution) => execution,
            Err(error) => {
                return Ok(refused(format!(
                    "Failed to create execution record: {error}"
                )));
            }
        };
        self.store_subscription(execution.id, session_id).await;
        let mut request = ExecuteRequest::new(pipeline, inputs, project_id);
        request.session_id = session_id;
        request.launcher = launcher;
        self.start(execution.id, request);
        Ok(json!({
            "success": true,
            "status": "running",
            "execution_id": execution.id.to_string(),
            "message": format!(
                "Pipeline '{name}' started. You will be notified when it completes."
            ),
        }))
    }

    /// Resumes a failed execution from its failure point, on the definition it was launched with.
    /// The current definition decides only whether the pipeline still exists and is enabled.
    pub async fn resume(&self, request: ResumeRequest) -> Result<Value, DomainError> {
        let id = request.execution_id;
        let Some(execution) = self.store.get_execution(id).await? else {
            return Ok(refused(format!("Execution '{id}' not found")));
        };
        if execution.status != ExecutionStatus::Failed {
            return Ok(refused(format!(
                "Only failed pipelines can be resumed (current status: {})",
                execution.status.as_str()
            )));
        }
        let name = execution.pipeline_name;
        if let Err(reply) = self.enabled(&name, execution.project_id).await {
            return Ok(reply);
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
        // Two callers may both have read the run as failed. Only the one that claims it goes on.
        if self
            .store
            .claim_failed_execution_for_resume(id)
            .await?
            .is_none()
        {
            return Ok(refused(format!(
                "Execution '{id}' is already being resumed or is no longer failed"
            )));
        }
        let reset = match self.store.reset_steps_from(id, &from).await {
            Ok(reset) => reset,
            Err(error) => {
                self.store
                    .update_execution_status(id, ExecutionStatus::Failed, None, None)
                    .await?;
                return Err(error);
            }
        };
        self.store_subscription(id, request.session_id).await;
        let mut execute = ExecuteRequest::new(pipeline, inputs, request.project_id);
        execute.session_id = request.session_id.or(execution.session_id);
        execute.launcher = request.launcher;
        self.start(id, execute);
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

    /// Cancels an execution and kills the agents it spawned. A bound caller that does not own the
    /// execution and every agent listed before the stop is refused before anything changes.
    pub async fn cancel(
        &self,
        execution_id: Uuid,
        caller: Option<&dyn MachineOwner>,
    ) -> Result<Value, DomainError> {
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
        // first read. It is too late to refuse, so an agent the caller does not own is left alone.
        if let Ok(Some(child)) = self.child_session(execution_id).await {
            for late in self.host.child_runs(child).await.unwrap_or_default() {
                let known = agents.iter().any(|agent| agent.id == late.id);
                let owned = match caller {
                    Some(caller) => caller.require_owned(late.machine_id).await.is_ok(),
                    None => true,
                };
                if !known && owned {
                    agents.push(late);
                }
            }
            let _ = self.sessions.close(child).await;
        }
        for agent in agents {
            let _ = self.host.kill(agent.id).await;
        }
        Ok(json!({
            "success": true,
            "status": "cancelled",
            "execution_id": execution_id.to_string(),
            "message": format!(
                "Pipeline '{}' execution {} has been cancelled.",
                execution.pipeline_name,
                &execution_id.to_string()[..8]
            ),
        }))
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
            .is_some_and(|run| !run.is_finished())
    }

    /// Drops every run this control started, and returns when none is left. Their rows stay as
    /// they are for restart recovery.
    pub async fn stop(&self) {
        let runs: Vec<JoinHandle<()>> = lock(&self.active).drain().map(|(_, run)| run).collect();
        for run in &runs {
            run.abort();
        }
        for run in runs {
            let _ = run.await;
        }
    }

    /// The current definition of an enabled pipeline, or the refusal.
    async fn enabled(&self, name: &str, project_id: Uuid) -> Result<Value, Value> {
        match self.loader.load_pipeline(name, project_id).await {
            Err(error) => Err(refused(format!("Invalid pipeline '{name}': {error}"))),
            Ok(None) => Err(refused(format!("Pipeline '{name}' not found"))),
            Ok(Some(pipeline)) if pipeline["enabled"] == false => {
                Err(refused(format!("Pipeline '{name}' is disabled")))
            }
            Ok(Some(pipeline)) => Ok(pipeline),
        }
    }

    /// Runs a stored execution in the background, under the lease it was admitted with: after
    /// that lease is lost its writes are refused, even when this daemon holds a later one.
    fn start(&self, execution_id: Uuid, mut request: ExecuteRequest) {
        request.execution_id = Some(execution_id);
        let (executor, store) = (Arc::clone(&self.executor), Arc::clone(&self.store));
        let on_list = Arc::clone(&self.active);
        let work = async move {
            let _leave = Leave {
                active: on_list,
                execution_id,
            };
            match executor.execute(request).await {
                Ok(_) | Err(ExecError::ApprovalRequired(_)) => {}
                Err(error) => fail_unfinished(&store, execution_id, &error.to_string()).await,
            }
        };
        let work = self.pool.capture_fence().scope(work);
        // Held across the spawn, so the run cannot leave the list before it is on it.
        let mut active = lock(&self.active);
        active.insert(execution_id, tokio::spawn(work));
    }

    /// Drops an execution's run and waits until it is gone. A step that cancels its own run is
    /// inside that run: it is left to finish its call, after which the executor reads the
    /// cancelled row and stops.
    async fn drop_run(&self, execution_id: Uuid) {
        let run = {
            let mut active = lock(&self.active);
            let own = active
                .get(&execution_id)
                .is_some_and(|run| Some(run.id()) == tokio::task::try_id());
            if own {
                None
            } else {
                active.remove(&execution_id)
            }
        };
        if let Some(run) = run {
            run.abort();
            let _ = run.await;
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
