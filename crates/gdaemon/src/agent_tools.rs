use std::sync::Arc;

use gobby_agents::apply_definition::ActivationTask;
use gobby_agents::apply_persona::{ApplyPersonaError, ApplyPersonaInput, apply_persona};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolError, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_tasks::detail::resolve_mcp_task_reference;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub(crate) fn family(pool: Arc<Pool>) -> Box<dyn ToolFamily> {
    Box::new(AgentTools(pool))
}

struct AgentTools(Arc<Pool>);

#[derive(Deserialize)]
struct ApplyPersonaArgs {
    agent: String,
    variables: Option<Map<String, Value>>,
    task_id: Option<String>,
}

impl JsonSchema for ApplyPersonaArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ApplyPersonaArgs".into()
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
        .expect("valid apply_persona schema")
    }
}

impl ToolFamily for AgentTools {
    fn server(&self) -> ToolServer {
        let pool = Arc::clone(&self.0);
        ToolServer::new(
            "gobby-agents",
            "Agent spawning - start, monitor, and manage subagents",
            vec![ToolDefinition::new(
                "apply_persona",
                "Switch the current session's persona prompt and skills live, preserving its seat.",
                move |ctx, args| {
                    let pool = Arc::clone(&pool);
                    async move { apply(&pool, &ctx, args).await }
                },
            )],
        )
    }
}

async fn apply(pool: &Pool, ctx: &ToolContext, args: ApplyPersonaArgs) -> Result<Value, ToolError> {
    let Some(session_id) = ctx.session_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(json!({
            "success": false,
            "error": "No session context — cannot apply persona"
        }));
    };
    let session_id =
        Uuid::parse_str(session_id).map_err(|_| execution_error("Invalid session id".into()))?;
    let task_id = args.task_id.as_deref().filter(|id| !id.is_empty());
    let task_reference = match task_id {
        Some(id) => resolve_task(pool, session_id, ctx.project_id.as_deref(), id).await,
        None => None,
    };
    let task = match (task_id, task_reference.as_deref()) {
        (None, _) => ActivationTask::None,
        (Some(_), Some(reference)) => ActivationTask::Resolved { reference },
        (Some(_), None) => ActivationTask::Refused,
    };
    let result = apply_persona(
        pool,
        ApplyPersonaInput {
            session_id,
            agent: &args.agent,
            variables: args.variables.as_ref(),
            task,
        },
    )
    .await
    .map_err(persona_error)?;
    if let Some(agent) = result.invalid_definition {
        tracing::warn!(agent = %agent, "Failed to parse agent definition");
    }
    let mut answer = result.answer;
    if let Some(fields) = answer.as_object_mut()
        && fields.get("success") == Some(&Value::Bool(true))
    {
        fields.remove("success");
    }
    Ok(answer)
}

async fn resolve_task(
    pool: &Pool,
    session_id: Uuid,
    context_project: Option<&str>,
    reference: &str,
) -> Option<String> {
    let client = pool.get().await.ok()?;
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
    let id = resolve_mcp_task_reference(&client, reference, Some(project))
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
        )) => "The Gobby PostgreSQL hub is unavailable".into(),
        error => error.to_string(),
    };
    execution_error(message)
}

fn execution_error(message: String) -> ToolError {
    ToolError::Failed {
        code: "EXECUTION_ERROR".into(),
        message,
    }
}
