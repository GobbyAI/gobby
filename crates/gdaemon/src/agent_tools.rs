use std::sync::{Arc, OnceLock};

use gobby_agents::activation::ActivationError;
use gobby_agents::apply_definition::{
    ActivationTask, ApplyDefinitionError, ApplyDefinitionInput, apply_agent_definition,
};
use gobby_agents::apply_persona::{ApplyPersonaError, ApplyPersonaInput, apply_persona};
use gobby_ai::providers::capabilities::CapabilityCoordinator;
use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolError, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_tasks::detail::resolve_mcp_task_reference;
use gobby_terminals::WorkspaceRead;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::agent_spawn::SpawnSlot;
use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::websocket::broker::BroadcastBroker;

mod assignment;
mod attachment_facts;
pub(crate) mod attachment_wakes;
mod attachments;
pub(crate) mod checkpoint;
pub mod coordination_wait;
pub(crate) mod daemon_notices;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod end_run;
mod messaging;
#[cfg(test)]
mod read_surface_tests;
mod read_tools;
mod spawn;
mod spawn_preview;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod termination;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod termination_admission;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod unregister;
mod wait;

pub use assignment::install_assignment_notifier;
pub(crate) use attachment_facts::MailboxFacts;

const HUB_UNAVAILABLE: &str = "The Gobby PostgreSQL hub is unavailable";
const ACTIVATION_FAILED: &str = "Agent definition activation failed";
const SERVER: &str = "gobby-agents";
const DESCRIPTION: &str = "Agent spawning - start, monitor, and manage subagents";

/// The provider catalogs' collector as the spawn preview reaches it. The tool family is
/// built before the AI services exist, so the daemon binds the collector once they do.
#[derive(Clone, Default)]
pub(crate) struct PreviewCapabilities(Arc<OnceLock<Arc<CapabilityCoordinator>>>);

impl PreviewCapabilities {
    /// Binds `collector`, if there is one. Only the first bind takes.
    pub(crate) fn bind(&self, collector: Option<Arc<CapabilityCoordinator>>) {
        if let Some(collector) = collector {
            let _ignored = self.0.set(collector);
        }
    }

    fn current(&self) -> Option<&CapabilityCoordinator> {
        self.0.get().map(Arc::as_ref)
    }
}

pub(crate) fn family(
    pool: Arc<Pool>,
    broker: Option<BroadcastBroker>,
    workspaces: Option<Arc<WorkspaceRead>>,
    services: &Extensions,
    spawn: Option<Arc<SpawnSlot>>,
    capabilities: PreviewCapabilities,
    #[cfg(unix)] worker_ops: crate::lifecycle::worker_ops::WorkerOps,
) -> Box<dyn ToolFamily> {
    let wait_terminals = wait::TerminalRuntime::new(&pool, services);
    let checkpoint = checkpoint::Runtime::new(Arc::clone(&pool), services);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let termination =
        termination::Runtime::new(Arc::clone(&pool), services, wait_terminals.native());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let unregister = unregister::Runtime::new(Arc::clone(&pool), services);
    let reads = read_tools::ReadTools::new(Arc::clone(&pool), wait_terminals.clone(), services);
    let wakes = Arc::new(attachment_wakes::WorkerWake {
        pool: Arc::clone(&pool),
        #[cfg(unix)]
        worker_ops,
        #[cfg(not(unix))]
        worker_ops: std::marker::PhantomData::<crate::lifecycle::worker_channel::WorkerLink>,
        #[cfg(unix)]
        notice: false,
    });
    Box::new(AgentTools {
        pool,
        wakes,
        broker,
        workspaces,
        wait_terminals,
        checkpoint,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        termination,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        unregister,
        reads,
        spawn,
        capabilities,
    })
}

struct AgentTools {
    pool: Arc<Pool>,
    wakes: Arc<attachment_wakes::WorkerWake>,
    broker: Option<BroadcastBroker>,
    spawn: Option<Arc<SpawnSlot>>,
    capabilities: PreviewCapabilities,
    /// Announces the pane labels a definition change clears; served only when both
    /// workspace routes are native.
    workspaces: Option<Arc<WorkspaceRead>>,
    wait_terminals: wait::TerminalRuntime,
    checkpoint: checkpoint::Runtime,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    termination: termination::Runtime,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    unregister: unregister::Runtime,
    reads: read_tools::ReadTools,
}

#[derive(Deserialize)]
struct ApplyAgentArgs {
    agent: String,
    variables: Option<Map<String, Value>>,
    task_id: Option<String>,
}

impl JsonSchema for ApplyAgentArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ApplyAgentArgs".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::Schema::try_from(json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string"},
                "variables": {"type": "object"},
                "task_id": {"type": "string"}
            },
            "required": ["agent"]
        }))
        .expect("valid agent activation schema")
    }
}

impl ToolFamily for AgentTools {
    fn server(&self) -> ToolServer {
        let persona_pool = Arc::clone(&self.pool);
        let definition_pool = Arc::clone(&self.pool);
        let workspaces = self.workspaces.clone();
        let mut tools = vec![
            ToolDefinition::new(
                "apply_persona",
                "Switch the current session's persona prompt and skills live, preserving its seat.",
                move |ctx, args| {
                    let pool = Arc::clone(&persona_pool);
                    async move { apply_persona_tool(&pool, &ctx, args).await }
                },
            ),
            ToolDefinition::new(
                "apply_agent_definition",
                "Activate an agent definition on the current session: prompt, rules, skills, variables, tool restrictions and step workflow without opening another pane.",
                move |ctx, args| {
                    let pool = Arc::clone(&definition_pool);
                    let workspaces = workspaces.clone();
                    async move { apply_definition_tool(&pool, workspaces.as_ref(), &ctx, args).await }
                },
            ),
            attachments::send_tool(
                Arc::clone(&self.pool),
                self.wakes.clone(),
                self.broker.clone(),
            ),
            attachments::get_tool(Arc::clone(&self.pool)),
        ];
        tools.extend(self.reads.definitions());
        tools.extend(messaging::tools(
            Arc::clone(&self.pool),
            self.wakes.clone(),
            self.broker.clone(),
        ));
        tools.extend(spawn_preview::tools(
            Arc::clone(&self.pool),
            self.capabilities.clone(),
        ));
        tools.push(wait::agent_tool(Arc::clone(&self.pool)));
        tools.push(wait::output_tool(
            Arc::clone(&self.pool),
            self.wait_terminals.clone(),
        ));
        tools.push(spawn::tool(self.spawn.clone()));
        tools.push(self.checkpoint.tool());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            tools.extend(termination::tools(self.termination.clone()));
            tools.push(end_run::tool(self.termination.clone()));
            tools.push(unregister::tool(self.unregister.clone()));
        }
        ToolServer::new(SERVER, DESCRIPTION, tools)
    }
}

async fn apply_persona_tool(
    pool: &Pool,
    ctx: &ToolContext,
    args: ApplyAgentArgs,
) -> Result<Value, ToolError> {
    let Some(session_id) = ctx.session_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(json!({
            "success": false,
            "error": "No session context — cannot apply persona"
        }));
    };
    let session_id =
        Uuid::parse_str(session_id).map_err(|_| execution_error("Invalid session id".into()))?;
    let task_id = args.task_id.as_deref().filter(|id| !id.is_empty());
    let task_reference = resolve_task(pool, session_id, ctx.project_id.as_deref(), task_id)
        .await
        .ok()
        .flatten();
    let result = apply_persona(
        pool,
        ApplyPersonaInput {
            session_id,
            agent: &args.agent,
            variables: args.variables.as_ref(),
            task: activation_task(task_id, task_reference.as_deref()),
        },
    )
    .await
    .map_err(persona_error)?;
    if let Some(agent) = result.invalid_definition {
        tracing::warn!(agent = %agent, "Failed to parse agent definition");
    }
    Ok(normalize_success(result.answer))
}

async fn apply_definition_tool(
    pool: &Pool,
    workspaces: Option<&Arc<WorkspaceRead>>,
    ctx: &ToolContext,
    args: ApplyAgentArgs,
) -> Result<Value, ToolError> {
    let Some(session_id) = ctx.session_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(json!({
            "success": false,
            "error_code": "session_unavailable",
            "error": "No session context"
        }));
    };
    let session_id =
        Uuid::parse_str(session_id).map_err(|_| execution_error("Invalid session id".into()))?;
    let task_id = args.task_id.as_deref().filter(|id| !id.is_empty());
    let task_reference = resolve_task(pool, session_id, None, task_id)
        .await
        .map_err(|error| definition_execution_error(hub_unavailable(&error)))?;
    let home = gobby_core::gobby_home()
        .map_err(|_| execution_error("The Gobby home directory is unavailable".into()))?;
    let binding = AgentWorkspaceBinding::new(home.join("agents_workspaces"));
    let result = apply_agent_definition(
        pool,
        &binding,
        ApplyDefinitionInput {
            session_id,
            agent: &args.agent,
            variables: args.variables.as_ref(),
            cli_source: None,
            relaunch: true,
            configured_base: None,
            task: activation_task(task_id, task_reference.as_deref()),
        },
    )
    .await
    .map_err(definition_error)?;
    // The change has committed: announce each pane it cleared, detached as
    // `runner_broadcasting.py:142-163` does, so the tool never waits for the workspace fence.
    if let Some(workspaces) = workspaces {
        for pane in result.cleared_panes {
            let workspaces = Arc::clone(workspaces);
            tokio::spawn(async move { workspaces.publish_pane_label(pane).await });
        }
    }
    if let Some(agent) = result.invalid_definition {
        tracing::warn!(agent = %agent, "Failed to parse agent definition");
    }
    if result
        .step_recovery
        .is_some_and(|recovery| recovery.is_err())
        || result.step_read_error.is_some()
    {
        tracing::warn!("Step workflow pending");
    }
    Ok(normalize_success(result.answer))
}

fn normalize_success(mut answer: Value) -> Value {
    if let Some(fields) = answer.as_object_mut()
        && fields.get("success") == Some(&Value::Bool(true))
    {
        fields.remove("success");
    }
    answer
}

fn activation_task<'a>(requested: Option<&str>, resolved: Option<&'a str>) -> ActivationTask<'a> {
    match (requested, resolved) {
        (None, _) => ActivationTask::None,
        (Some(_), Some(reference)) => ActivationTask::Resolved { reference },
        (Some(_), None) => ActivationTask::Refused,
    }
}

async fn resolve_task(
    pool: &Pool,
    session_id: Uuid,
    context_project: Option<&str>,
    reference: Option<&str>,
) -> Result<Option<String>, PoolError> {
    let Some(reference) = reference else {
        return Ok(None);
    };
    let client = pool.get().await?;
    Ok(resolve_task_in(&client, session_id, context_project, reference).await)
}

async fn resolve_task_in(
    client: &Client,
    session_id: Uuid,
    context_project: Option<&str>,
    reference: &str,
) -> Option<String> {
    let session_project: Option<String> = match client
        .query_opt(
            "SELECT project_id::text FROM sessions WHERE id = $1",
            &[&session_id],
        )
        .await
        .ok()?
    {
        Some(row) => row.try_get(0).ok()?,
        None => None,
    };
    let project = session_project
        .as_deref()
        .or(context_project)
        .filter(|id| !id.is_empty())?;
    let id = resolve_mcp_task_reference(client, reference, Some(project))
        .await
        .ok()?
        .ok()?;
    let task_id = Uuid::parse_str(&id).ok()?;
    let sequence: Option<String> = client
        .query_opt("SELECT seq_num::text FROM tasks WHERE id = $1", &[&task_id])
        .await
        .ok()??
        .try_get(0)
        .ok()?;
    Some(sequence.map_or(id, |seq| format!("#{seq}")))
}

fn persona_error(error: ApplyPersonaError) -> ToolError {
    let message = match error {
        ApplyPersonaError::Transaction(TransactionError::Pool(
            PoolError::Unavailable { .. } | PoolError::RuntimeRoleUnavailable { .. },
        ))
        | ApplyPersonaError::Variables(SessionVariableError::Transaction(
            TransactionError::Pool(
                PoolError::Unavailable { .. } | PoolError::RuntimeRoleUnavailable { .. },
            ),
        )) => HUB_UNAVAILABLE.into(),
        error => error.to_string(),
    };
    execution_error(message)
}

fn definition_error(error: ApplyDefinitionError) -> ToolError {
    let unavailable = match &error {
        ApplyDefinitionError::Transaction(TransactionError::Pool(error))
        | ApplyDefinitionError::Variables(SessionVariableError::Transaction(
            TransactionError::Pool(error),
        )) => hub_unavailable(error),
        ApplyDefinitionError::Commit(error) => activation_hub_unavailable(error),
        _ => false,
    };
    definition_execution_error(unavailable)
}

fn activation_hub_unavailable(error: &ActivationError) -> bool {
    match error {
        ActivationError::Variables(SessionVariableError::Transaction(TransactionError::Pool(
            error,
        ))) => hub_unavailable(error),
        ActivationError::WorkspaceRollback { cause, .. } => activation_hub_unavailable(cause),
        _ => false,
    }
}

fn hub_unavailable(error: &PoolError) -> bool {
    matches!(
        error,
        PoolError::Unavailable { .. } | PoolError::RuntimeRoleUnavailable { .. }
    )
}

fn definition_execution_error(unavailable: bool) -> ToolError {
    let message = if unavailable {
        HUB_UNAVAILABLE
    } else {
        ACTIVATION_FAILED
    };
    execution_error(message.into())
}

fn execution_error(message: String) -> ToolError {
    ToolError::Failed {
        code: "EXECUTION_ERROR".into(),
        message,
    }
}
