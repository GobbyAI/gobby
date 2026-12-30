//! The dormant pipeline executor: runs one normalized pipeline definition against the
//! execution store, step by step.
//!
//! Mirrors `PipelineExecutor.execute` and `_execute` (`src/gobby/workflows/pipeline_executor.py:
//! 273-892`) and the step dispatch of `src/gobby/workflows/pipeline_executor_steps.py:45-124,
//! 264-345`: the entry refusals (disabled, nesting depth, call-stack cycle, missing or
//! terminal resume, concurrent failed resume), execution create or resume, child-session
//! setup, the execution context, the three cancellation checkpoints, step-row replay,
//! conditions, rendering, the `wait`, `exec`, `prompt`, `invoke_pipeline` and `mcp` handlers,
//! step output classification, the failed-steps safety net, pipeline outputs, the failure
//! handler and pipeline events.
//!
//! The approval gate, the approve and reject decisions and the expiry pass are in
//! [`approvals`]; resuming an approved run is in [`decisions`].
//!
//! Background runs, resume and cancel are in [`crate::runs`]. The collaborator seams are in
//! [`host`], except the LLM, completion and tool seams beside their handlers in [`prompt`],
//! [`wait`] and [`mcp`]. Without a wait host a `wait` step fails with Python's missing-registry
//! text; without a tool host an `mcp` step fails with its missing-tool-proxy text. Nothing here
//! is wired into the daemon yet. The executor never logs a rendered command, a tool call or its
//! reply.

mod approvals;
mod context;
mod decisions;
mod exec;
mod host;
mod mcp;
mod nested;
mod prompt;
mod steps;
mod wait;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use gobby_core::json::{Json, PYTHON, dumps};
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::FenceCapture;
use gobby_runtime::pystr;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::executions::{CreateExecution, ExecutionStatus, ExecutionStore, PipelineExecution};
use crate::render::StepRenderer;

use context::{RunSessions, truthy};

pub use approvals::{
    ApprovalManager, ExpiryPass, approve_step, expire_approval_timeouts, reject_step,
};
pub(crate) use approvals::{execution_missing, token_refused};
pub use context::{ResolvedInputs, resolve_inputs, step_invocation_id};
pub(crate) use decisions::Approved;
pub use exec::{
    ChildEnvironment, ChildWorkingDirectory, CommandRunner, ExecOutcome, ExecRequest, run_exec_step,
};
pub use host::{
    ApprovalGate, ApprovalRequired, BoxFuture, CompletionDelivery, ExecError, PipelineEvents,
    PipelineLoader, PipelineSessions, ProjectContext, RegisterSession, SessionRecord,
};
pub use mcp::{
    MemoryStepAudit, MemoryWrite, SdkReply, ToolCall, ToolCallFailure, ToolHost, ToolReply,
};
pub use prompt::{PROMPT_STEP_CALLER, PromptFailure, PromptRunner, run_prompt_step};
pub use wait::{WaitFailure, WaitHost, WaitRequest};

/// The pipeline settings one top-level run reads (Python `PipelineConfig`).
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineConfig {
    /// Deepest allowed `invoke_pipeline` nesting (Python default 10, range 1-100).
    pub nesting_depth_limit: u32,
    /// The LLM feature configuration passed to every prompt step, opaque to the executor.
    pub prompt_step: Value,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            nesting_depth_limit: 10,
            prompt_step: Value::Object(Map::new()),
        }
    }
}

/// Resolves the current pipeline settings; read once per top-level run, and the nested runs
/// of that run share the result (`pipeline_executor.py:273-302`).
pub type ConfigSource = Arc<dyn Fn() -> PipelineConfig + Send + Sync>;

/// Resolves the current LLM service at each prompt step; `None` means none is configured.
pub type PromptRunnerSource = Arc<dyn Fn() -> Option<Arc<dyn PromptRunner>> + Send + Sync>;

/// One call of [`Executor::execute`]. `Debug` names the pipeline and the input keys, never
/// the definition or the input values.
#[derive(Clone, PartialEq)]
pub struct ExecuteRequest {
    /// The normalized pipeline definition ([`crate::model::normalize`]).
    pub pipeline: Value,
    /// The caller's inputs.
    pub inputs: Map<String, Value>,
    pub project_id: Uuid,
    /// An existing execution to resume.
    pub execution_id: Option<Uuid>,
    /// The session that triggered the run.
    pub session_id: Option<Uuid>,
    /// Nesting depth; 0 for a top-level run.
    pub depth: u32,
    /// Names of the pipelines already on the call stack.
    pub pipeline_stack: BTreeSet<String>,
    /// The original caller's session, passed down to nested runs.
    pub parent_session_id: Option<Uuid>,
    pub(crate) parent_execution_id: Option<Uuid>,
    /// The caller scope of the request that launched the run. Nested runs inherit it.
    pub launcher: LauncherScope,
}

impl fmt::Debug for ExecuteRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExecuteRequest")
            .field("pipeline", &self.pipeline.get("name"))
            .field("inputs", &self.inputs.keys().collect::<Vec<_>>())
            .field("project_id", &self.project_id)
            .field("execution_id", &self.execution_id)
            .field("session_id", &self.session_id)
            .field("depth", &self.depth)
            .field("pipeline_stack", &self.pipeline_stack)
            .field("parent_session_id", &self.parent_session_id)
            .finish()
    }
}

impl ExecuteRequest {
    /// A top-level run of `pipeline` with `inputs`.
    pub fn new(
        pipeline: Value,
        inputs: Map<String, Value>,
        project_id: Uuid,
        launcher: LauncherScope,
    ) -> Self {
        Self {
            pipeline,
            inputs,
            project_id,
            execution_id: None,
            session_id: None,
            depth: 0,
            pipeline_stack: BTreeSet::new(),
            parent_session_id: None,
            parent_execution_id: None,
            launcher,
        }
    }
}

/// Runs pipelines. The approval gate and the command runner are required; every other
/// collaborator is optional and, when absent, behaves as Python does without it.
pub struct Executor {
    store: ExecutionStore,
    renderer: Arc<StepRenderer>,
    approvals: Arc<dyn ApprovalGate>,
    runner: Arc<dyn CommandRunner>,
    system_session_id: Uuid,
    settings: ConfigSource,
    prompts: Option<PromptRunnerSource>,
    loader: Option<Arc<dyn PipelineLoader>>,
    events: Option<Arc<dyn PipelineEvents>>,
    sessions: Option<Arc<dyn PipelineSessions>>,
    project: Option<Arc<dyn ProjectContext>>,
    delivery: Option<Arc<dyn CompletionDelivery>>,
    wait_host: Option<Arc<dyn WaitHost>>,
    tool_host: Option<Arc<dyn ToolHost>>,
}

/// Names which collaborators are set; never prints a value.
impl fmt::Debug for Executor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Executor")
            .field("renderer", &self.renderer)
            .field("system_session_id", &self.system_session_id)
            .field("prompts", &self.prompts.is_some())
            .field("loader", &self.loader.is_some())
            .field("events", &self.events.is_some())
            .field("sessions", &self.sessions.is_some())
            .field("project", &self.project.is_some())
            .field("delivery", &self.delivery.is_some())
            .field("wait_host", &self.wait_host.is_some())
            .field("tool_host", &self.tool_host.is_some())
            .finish_non_exhaustive()
    }
}

/// One run's state: what the step loop advances and the failure handler reads.
struct Run<'a> {
    pipeline: &'a Value,
    name: String,
    epoch: &'a PipelineConfig,
    inputs: Map<String, Value>,
    project_id: Uuid,
    session_id: Option<Uuid>,
    parent_session_id: Option<Uuid>,
    launcher: LauncherScope,
    depth: u32,
    stack: BTreeSet<String>,
    execution: PipelineExecution,
    prior: Option<ExecutionStatus>,
    sessions: RunSessions,
    /// The step row marked RUNNING and not yet completed, skipped or abandoned.
    running_step: Option<i32>,
}

impl Executor {
    /// An executor over `store` with the default [`PipelineConfig`], no LLM service, no
    /// loader, no event callback, no session manager, no project context, no completion
    /// delivery, no wait host and no tool host. `system_session_id` stands in for a missing
    /// caller session (`gobby_core::hub_identity::system_session_id`).
    pub fn new(
        store: ExecutionStore,
        renderer: StepRenderer,
        approvals: Arc<dyn ApprovalGate>,
        runner: Arc<dyn CommandRunner>,
        system_session_id: Uuid,
    ) -> Self {
        Self {
            store,
            renderer: Arc::new(renderer),
            approvals,
            runner,
            system_session_id,
            settings: Arc::new(PipelineConfig::default),
            prompts: None,
            loader: None,
            events: None,
            sessions: None,
            project: None,
            delivery: None,
            wait_host: None,
            tool_host: None,
        }
    }

    pub fn with_config_source(mut self, source: ConfigSource) -> Self {
        self.settings = source;
        self
    }

    pub(crate) fn for_runtime(mut self, machine: Uuid) -> Self {
        self.store = self.store.for_project(None).on_machine(machine);
        self
    }

    pub fn with_prompt_runners(mut self, source: PromptRunnerSource) -> Self {
        self.prompts = Some(source);
        self
    }

    pub fn with_loader(mut self, loader: Arc<dyn PipelineLoader>) -> Self {
        self.loader = Some(loader);
        self
    }

    pub fn with_events(mut self, events: Arc<dyn PipelineEvents>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_sessions(mut self, sessions: Arc<dyn PipelineSessions>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    pub fn with_project_context(mut self, project: Arc<dyn ProjectContext>) -> Self {
        self.project = Some(project);
        self
    }

    pub fn with_delivery(mut self, delivery: Arc<dyn CompletionDelivery>) -> Self {
        self.delivery = Some(delivery);
        self
    }

    /// The completion registry that `wait` steps block on.
    pub fn with_wait_host(mut self, host: Arc<dyn WaitHost>) -> Self {
        self.wait_host = Some(host);
        self
    }

    /// The tool proxy that `mcp` steps call.
    pub fn with_tool_host(mut self, host: Arc<dyn ToolHost>) -> Self {
        self.tool_host = Some(host);
        self
    }

    /// Run or resume one pipeline and return its final execution row: completed, or
    /// cancelled when a cancellation was persisted at a checkpoint.
    ///
    /// Errors are Python's exceptions: an entry refusal leaves no row (or, for a terminal
    /// resume, a refused row that still emits `pipeline_failed`); any later error marks the
    /// running step and the execution failed with `{"error": text}` before returning, except
    /// [`ExecError::ApprovalRequired`], which passes through untouched.
    pub async fn execute(&self, request: ExecuteRequest) -> Result<PipelineExecution, ExecError> {
        let epoch = (self.settings)();
        self.run(request, &epoch).await
    }

    pub(crate) fn system_session_id(&self) -> Uuid {
        self.system_session_id
    }

    /// Close a pipeline's child session: only when it differs from the caller's and a
    /// session manager is set; failures are ignored (`pipeline_executor_events.py:81-105`).
    /// Exposed for the job runner's cancellation cleanup.
    pub async fn close_pipeline_session(
        &self,
        pipeline_session_id: Option<Uuid>,
        caller_session_id: Option<Uuid>,
    ) {
        let (Some(pipeline_session), Some(sessions)) = (pipeline_session_id, &self.sessions) else {
            return;
        };
        if Some(pipeline_session) == caller_session_id {
            return;
        }
        let _ = sessions.close(pipeline_session).await;
    }

    /// `_execute` under one settings epoch; nested runs re-enter here with the same epoch.
    fn run<'a>(
        &'a self,
        request: ExecuteRequest,
        epoch: &'a PipelineConfig,
    ) -> BoxFuture<'a, Result<PipelineExecution, ExecError>> {
        Box::pin(async move {
            self.store.check_run_lease()?;
            let ExecuteRequest {
                pipeline,
                inputs,
                project_id,
                execution_id,
                session_id,
                depth,
                pipeline_stack: mut stack,
                parent_session_id,
                parent_execution_id,
                launcher,
            } = request;
            let name = pipeline_name(&pipeline);
            if pipeline
                .get("enabled")
                .is_some_and(|enabled| !truthy(enabled))
            {
                return Err(ExecError::Invalid(format!("Pipeline '{name}' is disabled")));
            }
            let limit = epoch.nesting_depth_limit;
            if depth > limit {
                return Err(ExecError::Runtime(format!(
                    "Pipeline nesting depth limit exceeded ({depth} > {limit}). Pipeline \
                     '{name}' would exceed maximum recursion depth."
                )));
            }
            // A stack of only this pipeline is self-recursion, bounded by the depth limit.
            if stack.contains(&name) && stack.len() > 1 {
                let listed: Vec<String> = stack.iter().map(|entry| pystr::repr(entry)).collect();
                return Err(ExecError::Runtime(format!(
                    "Pipeline cycle detected: '{name}' is already in the call stack [{}].",
                    listed.join(", ")
                )));
            }
            stack.insert(name.clone());
            let (execution, prior) = match execution_id {
                Some(id) => {
                    let Some(row) = self.store.get_execution(id).await? else {
                        return Err(ExecError::Invalid(format!("Execution {id} not found")));
                    };
                    let prior = row.status;
                    (row, Some(prior))
                }
                None => {
                    let created = self
                        .store
                        .launch_execution(
                            CreateExecution {
                                pipeline_name: name.clone(),
                                inputs_json: Some(python_json(&Value::Object(inputs.clone()))),
                                session_id,
                                parent_execution_id,
                                definition_json: Some(python_json(&pipeline)),
                                project_id: Some(project_id),
                                ..CreateExecution::default()
                            },
                            &launcher,
                            None,
                        )
                        .await?;
                    (created, None)
                }
            };
            let launcher = self
                .store
                .stored_launcher(execution.id, project_id)
                .await?
                .unwrap_or(launcher);
            let mut run = Run {
                pipeline: &pipeline,
                name,
                epoch,
                inputs,
                project_id,
                session_id,
                parent_session_id,
                launcher,
                depth,
                stack,
                execution,
                prior,
                sessions: RunSessions {
                    pipeline: session_id,
                    caller: session_id,
                    parent: parent_session_id,
                },
                running_step: None,
            };
            let outcome = match self.claim(&mut run).await {
                Ok(Claim::Busy) => {
                    return Err(ExecError::Invalid(format!(
                        "Cannot resume execution {}: it is already being resumed",
                        run.execution.id
                    )));
                }
                Ok(Claim::Running) => self.drive(&mut run).await,
                Err(error) => Err(error),
            };
            match outcome {
                Err(error @ ExecError::ApprovalRequired(_)) => Err(error),
                Err(error) => Err(self.fail(&mut run, error).await),
                Ok(execution) => Ok(execution),
            }
        })
    }

    /// Refuse a terminal resume, claim a failed one, or mark the run RUNNING
    /// (`pipeline_executor.py:372-419`).
    async fn claim(&self, run: &mut Run<'_>) -> Result<Claim, ExecError> {
        let id = run.execution.id;
        let updated = match run.prior {
            Some(status @ (ExecutionStatus::Cancelled | ExecutionStatus::Completed)) => {
                return Err(ExecError::Invalid(format!(
                    "Cannot resume execution {id}: status is {} (terminal). Start a new \
                     execution instead.",
                    status.as_str()
                )));
            }
            Some(ExecutionStatus::Failed) => {
                match self.store.claim_failed_execution_for_resume(id).await? {
                    None => return Ok(Claim::Busy),
                    claimed => claimed,
                }
            }
            _ => {
                self.store
                    .update_execution_status(id, ExecutionStatus::Running, None, None)
                    .await?
            }
        };
        if let Some(updated) = updated {
            run.execution = updated;
        }
        Ok(Claim::Running)
    }

    /// The failure handler (`pipeline_executor.py:819-892`): mark the running step and the
    /// execution failed, then deliver, emit `pipeline_failed`, notify and close the session.
    /// The failed status write stores the error as the run's failure marker. When that write
    /// errors, the effects still run and the caller receives the store error, unless the run's
    /// lease was lost: then nothing is announced. Any other storage failure inside the handler
    /// is ignored and the original error is returned.
    async fn fail(&self, run: &mut Run<'_>, mut error: ExecError) -> ExecError {
        if FenceCapture::current_refused() || self.store.check_run_lease().is_err() {
            return error;
        }
        let text = error.to_string();
        if let Some(step) = run.running_step {
            let update = crate::executions::StepUpdate {
                status: Some(crate::executions::StepStatus::Failed),
                error: Some(&text),
                ..Default::default()
            };
            let _ = self.store.update_step_execution(step, update).await;
        }
        let outputs = python_json(&json!({"error": text}));
        match self
            .store
            .fail_execution(run.execution.id, Some(&outputs), &text)
            .await
        {
            Ok(Some(failed)) => run.execution = failed,
            Ok(None) => {}
            Err(store) => error = ExecError::Store(store),
        }
        // The lease this run started with is gone. The run may go on elsewhere, so a failure
        // that could not be recorded is not announced either.
        if FenceCapture::current_refused() || self.store.check_run_lease().is_err() {
            return error;
        }
        if let Some(delivery) = &self.delivery {
            delivery
                .webhook_failed(&run.execution, run.pipeline, &text)
                .await;
        }
        let payload = fields([
            ("pipeline_name", Value::String(run.name.clone())),
            ("error", Value::String(text.clone())),
        ]);
        self.emit("pipeline_failed", run.execution.id, payload)
            .await;
        if let Some(delivery) = &self.delivery {
            delivery
                .notify_completion(run.execution.id, "failed", &run.name, None, Some(&text))
                .await;
        }
        self.close_pipeline_session(run.sessions.pipeline, run.sessions.caller)
            .await;
        error
    }

    /// Emit one pipeline event; a failing callback is ignored
    /// (`pipeline_executor_events.py:18-34`).
    async fn emit(&self, event: &str, execution_id: Uuid, payload: Map<String, Value>) {
        if let Some(events) = &self.events
            && self.store.check_run_lease().is_ok()
        {
            let _ = events.emit(event, execution_id, payload).await;
        }
    }

    /// The execution row when a cancellation was persisted (`pipeline_executor.py:266-271`).
    async fn cancelled(&self, execution_id: Uuid) -> Result<Option<PipelineExecution>, ExecError> {
        Ok(self
            .store
            .get_execution(execution_id)
            .await?
            .filter(|execution| execution.status == ExecutionStatus::Cancelled))
    }
}

/// The outcome of [`Executor::claim`].
enum Claim {
    /// The run is RUNNING and owned by this call.
    Running,
    /// A concurrent caller already claimed the failed run.
    Busy,
}

/// The pipeline's name as Python formats it.
fn pipeline_name(pipeline: &Value) -> String {
    match pipeline.get("name") {
        Some(Value::String(name)) => name.clone(),
        Some(other) => context::python_str(other),
        None => "None".to_owned(),
    }
}

/// `json_dumps(value)`: Python's default `json.dumps`.
pub(crate) fn python_json(value: &Value) -> String {
    dumps(&Json::from(value), PYTHON).unwrap_or_else(|_| "null".to_owned())
}

/// An event payload in keyword order.
fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
    pairs
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}
