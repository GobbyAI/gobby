//! MCP tools for pipeline executions, and one tool per exposed pipeline.
//!
//! Mirrors the execution tools of `src/gobby/mcp_proxy/tools/workflows/_pipelines.py`,
//! `_pipeline_exposed.py`, `_query.py` and `__init__.py`.
//!
//! The run control and the approval store take no project, so the tools check it here first.

mod exposed;
mod reads;

use std::sync::{Arc, OnceLock, Weak};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::{
    LauncherScope, ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer,
};
use gobby_core::postgres_pool::Pool;
use gobby_runtime::pystr;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::project_context;
use crate::executions::{ExecutionStore, PipelineExecution};
use crate::executor::{ExecError, token_refused};
use crate::render::numeric;
use crate::resolve::{DiscoveredPipeline, resolve};
use crate::runs::{MachineOwner, ResumeRequest, RunControl, RunRequest, fail};
use crate::store::{ListDefinitions, PipelineStore};

const SERVER: &str = "gobby-workflows";

/// Decides which machines a bound caller owns.
pub trait MachineOwners: Send + Sync {
    /// The ownership check of `user_id`; a scope bound with no user owns nothing.
    fn owner(&self, user_id: Option<&str>) -> Arc<dyn MachineOwner>;
}

/// The collaborators of [`PipelineExecutionTools`].
pub struct ExecutionToolPorts {
    pub pool: Arc<Pool>,
    pub control: ExecutionControl,
    pub owners: Arc<dyn MachineOwners>,
}

/// The serve registry is built before the runtime. Keep a weak reference because
/// running a pipeline can dispatch tools back through that registry.
#[derive(Clone, Default)]
pub struct RunControlSlot(Arc<OnceLock<Weak<RunControl>>>);

impl RunControlSlot {
    /// Publish the run control once. Returns false if already bound.
    pub fn bind(&self, control: &Arc<RunControl>) -> bool {
        self.0.set(Arc::downgrade(control)).is_ok()
    }
}

/// Access to the runtime from the MCP registry or a standalone caller.
pub enum ExecutionControl {
    Ready(Arc<RunControl>),
    Deferred(RunControlSlot),
}

impl ExecutionControl {
    fn get(&self) -> Result<Arc<RunControl>, String> {
        match self {
            Self::Ready(control) => Ok(Arc::clone(control)),
            Self::Deferred(slot) => slot
                .0
                .get()
                .and_then(Weak::upgrade)
                .ok_or_else(|| "Native pipeline runtime is unavailable".to_owned()),
        }
    }
}

/// Execution tools composed into a caller-supplied registry.
pub struct PipelineExecutionTools {
    ports: Arc<ExecutionToolPorts>,
    exposed: Vec<DiscoveredPipeline>,
}

impl PipelineExecutionTools {
    /// `discovered` is the discovery of the daemon's start. As in Python, a definition that
    /// changes later changes what a call answers, not which tools are listed.
    pub fn new(ports: ExecutionToolPorts, discovered: Vec<DiscoveredPipeline>) -> Self {
        Self {
            ports: Arc::new(ports),
            exposed: discovered,
        }
    }

    fn tool(
        &self,
        action: Action,
        name: &'static str,
        description: &'static str,
        properties: Value,
        required: &[&str],
    ) -> ToolDefinition {
        let ports = Arc::clone(&self.ports);
        let known: Vec<String> = properties
            .as_object()
            .into_iter()
            .flat_map(Map::keys)
            .cloned()
            .collect();
        let schema = json!({"type": "object", "properties": properties, "required": required});
        ToolDefinition::from_input_schema(name, description, schema, move |context, args| {
            let ports = Arc::clone(&ports);
            // The published schema has no `additionalProperties`, as in Python, which refuses an
            // unknown argument in the call.
            let mut unknown: Vec<String> = args
                .as_object()
                .into_iter()
                .flat_map(Map::keys)
                .filter(|key| !known.contains(key))
                .cloned()
                .collect();
            unknown.sort();
            async move {
                if !unknown.is_empty() {
                    return Err(ToolError::InvalidArguments(format!(
                        "Unknown argument(s) for tool '{name}': {}",
                        unknown.join(", ")
                    )));
                }
                Ok(match verified(&context) {
                    Ok(caller) => action.call(&ports, &context, caller, &args).await,
                    Err(error) => Err(error),
                }
                .unwrap_or_else(|error| fail(&error)))
            }
        })
        .read_only(action.read_only())
    }
}

impl ToolFamily for PipelineExecutionTools {
    fn server(&self) -> ToolServer {
        let text = || json!({"type": "string"});
        let flag = |default: bool| json!({"type": "boolean", "default": default});
        let count = |default: i64| json!({"type": "integer", "default": default});
        let mut tools = vec![
            self.tool(
                Action::Run,
                "run_pipeline",
                "Run a pipeline by name with given inputs. project_id is derived from session \
                 context. Always returns immediately with execution_id. You will be notified when \
                 the pipeline completes.",
                json!({"name": text(), "inputs": {"type": "object"}, "continuation_prompt": text()}),
                &["name"],
            ),
            self.tool(
                Action::Resume,
                "resume_pipeline",
                "Resume a failed pipeline execution. Resets steps from the failure point (or \
                 from_step if specified) to PENDING, then re-executes. Only works on executions \
                 with status 'failed'.",
                json!({"execution_id": text(), "from_step": text()}),
                &["execution_id"],
            ),
            self.tool(
                Action::Cancel,
                "cancel_pipeline",
                "Cancel a running pipeline execution and kill associated agents.",
                json!({"execution_id": text()}),
                &["execution_id"],
            ),
            self.tool(
                Action::Fail,
                "fail_pipeline",
                "Fail the current pipeline step with an error message. Used as a guard step to \
                 halt execution when a condition is met.",
                json!({"message": text()}),
                &["message"],
            ),
            self.tool(
                Action::Approve,
                "approve_pipeline",
                "Approve a pipeline execution that is waiting for approval. The approver recorded \
                 is the authenticated caller.",
                json!({"token": text()}),
                &["token"],
            ),
            self.tool(
                Action::Reject,
                "reject_pipeline",
                "Reject a pipeline execution that is waiting for approval. The rejecter recorded \
                 is the authenticated caller.",
                json!({"token": text()}),
                &["token"],
            ),
            self.tool(
                Action::Status,
                "get_pipeline_status",
                "Get the status of a pipeline execution including step details.",
                json!({"execution_id": text()}),
                &["execution_id"],
            ),
            self.tool(
                Action::StepStatus,
                "get_step_status",
                "Get agent-step status for the current session. Shows the current installed step \
                 list and retained session/step variables. Includes the active agent, current \
                 step, and exit condition.",
                json!({"session_id": text()}),
                &[],
            ),
            self.tool(
                Action::List,
                "list_pipeline_executions",
                "List pipeline executions with optional filters and offset pagination. Returns a \
                 page of executions plus a filter-scoped total and status_summary. Use brief=True \
                 (default) for compact output.",
                json!({
                    "status": text(), "pipeline_name": text(), "session_id": text(),
                    "parent_execution_id": text(), "limit": count(50), "offset": count(0),
                    "brief": flag(true), "include_steps": flag(false),
                }),
                &[],
            ),
            self.tool(
                Action::Search,
                "search_pipeline_executions",
                "Search pipeline executions by text with offset pagination. Matches pipeline names \
                 and optionally step error messages. Combine with status filter to narrow results. \
                 Returns a page plus a filter-scoped total.",
                json!({
                    "query": text(), "search_errors": flag(true), "search_outputs": flag(false),
                    "status": text(), "limit": count(20), "offset": count(0),
                    "include_steps": flag(false),
                }),
                &["query"],
            ),
            self.tool(
                Action::ClearHistory,
                "clear_pipeline_execution_history",
                "Preview or clear terminal execution history for one pipeline in the current \
                 project. Defaults to a non-destructive preview; pass confirm=true to delete. \
                 Refuses deletion while any selected execution or descendant is active.",
                json!({"pipeline_name": text(), "confirm": flag(false)}),
                &["pipeline_name"],
            ),
            self.tool(
                Action::Evaluate,
                "evaluate_pipeline",
                "Validate a pipeline definition — structural checks without executing.",
                json!({"name": text()}),
                &["name"],
            ),
            self.tool(
                Action::Eval,
                "pipeline_eval",
                "Evaluate and return structured data within a pipeline. Pass a dict of key-value \
                 pairs; they become the step output. Use with template expressions to compute \
                 values from prior step outputs.",
                json!({"data": {"type": "object"}}),
                &["data"],
            ),
        ];
        tools.extend(exposed::tools(&self.ports, &self.exposed));
        ToolServer::new(
            SERVER,
            gobby_templates::mcp::WORKFLOWS_SERVER_DESCRIPTION,
            tools,
        )
    }
}

#[derive(Clone, Copy)]
enum Action {
    Run,
    Resume,
    Cancel,
    Fail,
    Approve,
    Reject,
    Status,
    StepStatus,
    List,
    Search,
    ClearHistory,
    Evaluate,
    Eval,
}

impl Action {
    fn read_only(self) -> bool {
        matches!(
            self,
            Self::Status
                | Self::StepStatus
                | Self::List
                | Self::Search
                | Self::Evaluate
                | Self::Eval
        )
    }

    async fn call(
        self,
        ports: &ExecutionToolPorts,
        context: &ToolContext,
        caller: &ToolCaller,
        args: &Value,
    ) -> Result<Value, String> {
        // The registry has checked that required arguments are there and have their type.
        let text = |field: &str| args[field].as_str().unwrap_or_default();
        match self {
            Self::Run => {
                let inputs = args["inputs"].as_object().cloned().unwrap_or_default();
                let continuation = args["continuation_prompt"].as_str().map(str::to_owned);
                run(ports, context, caller, text("name"), inputs, continuation).await
            }
            Self::Resume => resume(ports, context, caller, args).await,
            Self::Cancel => {
                let project = required_project(context)?;
                cancel(ports, project, caller, text("execution_id")).await
            }
            Self::Fail => Ok(fail(text("message"))),
            Self::Approve => decide(ports, context, caller, text("token"), true).await,
            Self::Reject => decide(ports, context, caller, text("token"), false).await,
            Self::Status => {
                let store = scoped(ports, required_project(context)?);
                reads::status(&store, text("execution_id")).await
            }
            Self::StepStatus => {
                reads::step_status(ports, context, args["session_id"].as_str()).await
            }
            Self::List => reads::list(&scoped(ports, required_project(context)?), args).await,
            Self::Search => reads::search(&scoped(ports, required_project(context)?), args).await,
            Self::ClearHistory => {
                let store = scoped(ports, required_project(context)?);
                reads::clear_history(&store, text("pipeline_name"), args["confirm"] == true).await
            }
            Self::Evaluate => evaluate(ports, project_context(context)?, text("name")).await,
            Self::Eval => Ok(coerced(&args["data"])),
        }
    }
}

fn message(error: DomainError) -> String {
    error.message().to_owned()
}

fn verified(context: &ToolContext) -> Result<&ToolCaller, String> {
    context
        .caller
        .as_ref()
        .ok_or_else(|| "Pipeline execution tools require a verified caller".to_owned())
}

fn required_project(context: &ToolContext) -> Result<Uuid, String> {
    project_context(context)?.ok_or_else(|| "No project context available".to_owned())
}

fn required_session(context: &ToolContext) -> Result<Uuid, String> {
    context
        .session_id
        .as_deref()
        .and_then(|session| Uuid::parse_str(session).ok())
        .ok_or_else(|| "No session context available".to_owned())
}

fn scoped(ports: &ExecutionToolPorts, project: Uuid) -> ExecutionStore {
    ExecutionStore::new(Arc::clone(&ports.pool), Some(project))
}

/// What a run started by this caller may do later, and whose machines the caller owns.
fn launcher(caller: &ToolCaller) -> LauncherScope {
    match caller {
        ToolCaller::ApiKey { user_id } | ToolCaller::Browser { user_id } => {
            LauncherScope::bound(Some(user_id.clone()))
        }
        ToolCaller::Session { user_id, .. } | ToolCaller::Agent { user_id, .. } => {
            LauncherScope::bound(user_id.clone())
        }
        ToolCaller::DaemonOwned { launcher } => launcher.clone(),
    }
}

async fn run(
    ports: &ExecutionToolPorts,
    context: &ToolContext,
    caller: &ToolCaller,
    name: &str,
    inputs: Map<String, Value>,
    continuation_prompt: Option<String>,
) -> Result<Value, String> {
    let session_id = required_session(context)?;
    let project_id = required_project(context)?;
    let request = RunRequest {
        name: name.to_owned(),
        inputs,
        project_id,
        session_id: Some(session_id),
        continuation_prompt,
        launcher: launcher(caller),
    };
    let control = ports.control.get()?;
    let admission = control.admit_mutation();
    tokio::spawn(async move { control.run_admitted(request, admission).await })
        .await
        .map_err(mutation_task_error)?
        .map_err(message)
}

async fn resume(
    ports: &ExecutionToolPorts,
    context: &ToolContext,
    caller: &ToolCaller,
    args: &Value,
) -> Result<Value, String> {
    let session_id = required_session(context)?;
    let project_id = required_project(context)?;
    let request = ResumeRequest {
        execution_id: execution_id(args["execution_id"].as_str().unwrap_or_default())?,
        project_id,
        session_id: Some(session_id),
        from_step: args["from_step"]
            .as_str()
            .filter(|step| !step.is_empty())
            .map(str::to_owned),
        launcher: launcher(caller),
    };
    let control = ports.control.get()?;
    let admission = control.admit_mutation().map_err(message)?;
    tokio::spawn(async move { admission.scope(control.resume_bound(request)).await })
        .await
        .map_err(mutation_task_error)?
        .map_err(message)
}

fn mutation_task_error(error: tokio::task::JoinError) -> String {
    format!("Pipeline operation task failed: {error}")
}

fn execution_id(text: &str) -> Result<Uuid, String> {
    Uuid::parse_str(text).map_err(|_| "Invalid execution id".to_owned())
}

async fn cancel(
    ports: &ExecutionToolPorts,
    project: Uuid,
    caller: &ToolCaller,
    id: &str,
) -> Result<Value, String> {
    let execution = execution_id(id)?;
    let control = ports.control.get()?;
    let admission = match control.admit_mutation() {
        Ok(admission) => admission,
        Err(error) => return Ok(fail(&message(error))),
    };
    let owner = match launcher(caller) {
        LauncherScope::Bound { user_id, .. } => Some(ports.owners.owner(user_id.as_deref())),
        LauncherScope::Unbound { .. } => None,
    };
    let store = scoped(ports, project);
    let id = id.to_owned();
    let origin = tokio::task::try_id();
    tokio::spawn(async move {
        admission
            .scope(async {
                // The run control reads any project's run. An execution never changes its project.
                if store.get_execution(execution).await?.is_none() {
                    return Err(DomainError::new(
                        DomainErrorClass::Missing,
                        format!("Execution '{id}' not found"),
                    ));
                }
                control
                    .cancel_bound(execution, owner.as_deref(), origin)
                    .await
            })
            .await
    })
    .await
    .map_err(mutation_task_error)?
    .map_err(message)
}

/// Names who decides an approval gate, from the verified caller and never from an argument. An
/// agent's token names its own session, whatever session the call is for.
fn decider(context: &ToolContext, caller: &ToolCaller) -> Option<String> {
    let calling = context
        .session_id
        .as_deref()
        .filter(|session| !session.is_empty())
        .map(|session| format!("session:{session}"));
    match caller {
        ToolCaller::Session { session_id, .. } | ToolCaller::Agent { session_id, .. } => {
            Some(format!("session:{session_id}"))
        }
        ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } => {
            Some(calling.unwrap_or_else(|| "operator".to_owned()))
        }
        ToolCaller::DaemonOwned { .. } => calling,
    }
}

async fn decide(
    ports: &ExecutionToolPorts,
    context: &ToolContext,
    caller: &ToolCaller,
    token: &str,
    approve: bool,
) -> Result<Value, String> {
    let project = required_project(context)?;
    let Some(decider) = decider(context, caller) else {
        return Ok(json!({
            "success": false,
            "error_code": "forbidden",
            "error": "Approval decisions need an authenticated caller",
        }));
    };
    let decided = decision(ports, project, caller, token, &decider, approve).await;
    match decided {
        Ok(execution) => Ok(json!({
            "success": true,
            "status": execution.status.as_str(),
            "execution_id": execution.id.to_string(),
        })),
        Err(ExecError::Invalid(error)) => Err(error),
        Err(error) if approve => Err(format!("Approval failed: {error}")),
        Err(error) => Err(format!("Rejection failed: {error}")),
    }
}

async fn decision(
    ports: &ExecutionToolPorts,
    project: Uuid,
    caller: &ToolCaller,
    token: &str,
    decider: &str,
    approve: bool,
) -> Result<PipelineExecution, ExecError> {
    let store = scoped(ports, project);
    let control = ports.control.get().map_err(ExecError::Invalid)?;
    let admission = control.admit_mutation()?;
    let launcher = launcher(caller);
    let token = token.to_owned();
    let decider = decider.to_owned();
    tokio::spawn(async move {
        // The run control decides any project's token, so another project's is refused here.
        let check = async {
            let owned = match store.get_step_by_approval_token(&token).await? {
                Some(step) => store.get_execution(step.execution_id).await?.is_some(),
                None => false,
            };
            if !owned {
                return Err(token_refused(&token));
            }
            Ok(())
        };
        if approve {
            let approved = admission
                .scope(async {
                    check.await?;
                    control
                        .approve_bound(&token, Some(&decider), launcher)
                        .await
                })
                .await?;
            control.wait_for_approval(approved).await
        } else {
            admission
                .scope(async {
                    check.await?;
                    control.reject_bound(&token, &decider).await
                })
                .await
        }
    })
    .await
    .map_err(|error| ExecError::Invalid(mutation_task_error(error)))?
}

async fn evaluate(
    ports: &ExecutionToolPorts,
    project: Option<Uuid>,
    name: &str,
) -> Result<Value, String> {
    let rows = PipelineStore::from_shared_pool(Arc::clone(&ports.pool))
        .list(ListDefinitions {
            project_id: project,
            ..ListDefinitions::default()
        })
        .await
        .map_err(message)?;
    let (level, code, text) = match resolve(&rows, name, project) {
        Ok(Some(_)) => (
            "info",
            "PIPELINE_TYPE",
            format!("'{name}' is a pipeline workflow — step checks skipped"),
        ),
        Ok(None) => (
            "error",
            "WORKFLOW_NOT_FOUND",
            format!("Workflow '{name}' not found"),
        ),
        Err(error) => (
            "error",
            "WORKFLOW_LOAD_ERROR",
            format!("Failed to load pipeline '{name}': {}", error.message()),
        ),
    };
    Ok(json!({
        "valid": level == "info",
        "workflow_name": name,
        "items": [{"layer": "structure", "level": level, "code": code, "message": text}],
        "step_trace": [],
        "lifecycle_path": [],
        "variables_declared": [],
    }))
}

/// Turns the text a template rendered back into booleans and numbers, at the top level only.
fn coerced(data: &Value) -> Value {
    let coerce = |value: &Value| {
        let Some(text) = value.as_str() else {
            return value.clone();
        };
        match pystr::lower(text).as_str() {
            "true" => json!(true),
            "false" => json!(false),
            _ => numeric(text).unwrap_or_else(|| value.clone()),
        }
    };
    data.as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.clone(), coerce(value)))
        .collect::<Map<_, _>>()
        .into()
}
