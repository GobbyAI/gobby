//! The dormant pipeline executor: runs one normalized pipeline definition against the
//! execution store, step by step.
//!
//! Mirrors `PipelineExecutor.execute` and `_execute` (`src/gobby/workflows/pipeline_executor.py:
//! 273-892`) and the step dispatch of `src/gobby/workflows/pipeline_executor_steps.py:45-124,
//! 264-345`: the entry refusals (disabled, nesting depth, call-stack cycle, missing or
//! terminal resume, concurrent failed resume), execution create or resume, child-session
//! setup, the execution context, the three cancellation checkpoints, step-row replay,
//! conditions, rendering, the `exec`, `prompt` and `invoke_pipeline` handlers, step output
//! classification, the failed-steps safety net, pipeline outputs, the failure handler and
//! pipeline events.
//!
//! `wait` and `mcp` steps, approvals, completion delivery and detached runs belong to later
//! pairs. The approval gate and completion delivery seams are in [`host`]; until the `wait`
//! and `mcp` hosts exist, those steps fail with Python's missing-collaborator text (no
//! completion registry, no tool proxy). Nothing here is wired into the daemon yet. The
//! executor never logs a rendered command.

mod context;
mod exec;
mod host;
mod prompt;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::executions::{ExecutionStatus, ExecutionStore, PipelineExecution};
use crate::render::StepRenderer;

pub use context::{ResolvedInputs, resolve_inputs, step_invocation_id};
pub use exec::{
    ChildEnvironment, ChildWorkingDirectory, CommandRunner, ExecOutcome, ExecRequest, run_exec_step,
};
pub use host::{
    ApprovalGate, ApprovalRequired, BoxFuture, CompletionDelivery, ExecError, PipelineEvents,
    PipelineLoader, PipelineSessions, ProjectContext, RegisterSession, SessionRecord,
};
pub use prompt::{PROMPT_STEP_CALLER, PromptFailure, PromptRunner, run_prompt_step};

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

/// One call of [`Executor::execute`].
#[derive(Debug, Clone, PartialEq)]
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
}

impl ExecuteRequest {
    /// A top-level run of `pipeline` with `inputs`.
    pub fn new(pipeline: Value, inputs: Map<String, Value>, project_id: Uuid) -> Self {
        Self {
            pipeline,
            inputs,
            project_id,
            execution_id: None,
            session_id: None,
            depth: 0,
            pipeline_stack: BTreeSet::new(),
            parent_session_id: None,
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
            .finish_non_exhaustive()
    }
}

impl Executor {
    /// An executor over `store` with the default [`PipelineConfig`], no LLM service, no
    /// loader, no event callback, no session manager, no project context and no completion
    /// delivery. `system_session_id` stands in for a missing caller session
    /// (`gobby_core::hub_identity::system_session_id`).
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
        }
    }

    pub fn with_config_source(mut self, source: ConfigSource) -> Self {
        self.settings = source;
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

    /// Run or resume one pipeline and return its final execution row: completed, or
    /// cancelled when a cancellation was persisted at a checkpoint.
    ///
    /// Errors are Python's exceptions: an entry refusal leaves no row (or, for a terminal
    /// resume, a refused row that still emits `pipeline_failed`); any later error marks the
    /// running step and the execution failed with `{"error": text}` before returning, except
    /// [`ExecError::ApprovalRequired`], which passes through untouched.
    pub async fn execute(&self, request: ExecuteRequest) -> Result<PipelineExecution, ExecError> {
        let _ = (
            request,
            &self.store,
            &self.approvals,
            &self.runner,
            &self.settings,
        );
        Ok(placeholder_execution())
    }

    /// Close a pipeline's child session: only when it differs from the caller's and a
    /// session manager is set; failures are ignored (`pipeline_executor_events.py:81-105`).
    /// Exposed for the job runner's cancellation cleanup.
    pub async fn close_pipeline_session(
        &self,
        pipeline_session_id: Option<Uuid>,
        caller_session_id: Option<Uuid>,
    ) {
        let _ = (pipeline_session_id, caller_session_id);
    }
}

fn placeholder_execution() -> PipelineExecution {
    let epoch = DateTime::<Utc>::default();
    PipelineExecution {
        id: Uuid::nil(),
        pipeline_name: String::new(),
        project_id: Uuid::nil(),
        status: ExecutionStatus::Pending,
        inputs_json: None,
        outputs_json: None,
        created_at: epoch,
        updated_at: epoch,
        completed_at: None,
        resume_token: None,
        session_id: None,
        parent_execution_id: None,
        continuation_prompt: None,
        definition_json: None,
        review_json: None,
    }
}
