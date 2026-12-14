//! Dormant HTTP MCP shortcuts over the Sessions variable APIs.

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_sessions::ports::DefinitionCapabilities;
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use gobby_sessions::variables::{
    VariableScope, VariableWrite, full_layered_variables, set_variable, step_variables,
};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct SessionTools {
    pub(super) pool: Arc<Pool>,
    pub(super) definitions: Arc<dyn DefinitionCapabilities>,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    #[default]
    Session,
    Step,
}

impl From<Scope> for VariableScope {
    fn from(scope: Scope) -> Self {
        match scope {
            Scope::Session => Self::Session,
            Scope::Step => Self::Step,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct GetVariable {
    session_id: String,
    #[serde(default)]
    #[schemars(schema_with = "optional_name_schema")]
    name: Option<String>,
    #[serde(default)]
    #[schemars(schema_with = "scope_schema")]
    scope: Scope,
    #[serde(default = "brief_default")]
    brief: bool,
}

#[derive(Deserialize, JsonSchema)]
struct SetVariable {
    session_id: String,
    name: String,
    #[schemars(schema_with = "variable_value_schema")]
    value: Value,
    #[serde(default)]
    #[schemars(schema_with = "scope_schema")]
    scope: Scope,
}

fn brief_default() -> bool {
    true
}

fn optional_name_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"anyOf": [{"type": "string"}, {"type": "null"}], "default": null})
}

fn scope_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "string", "enum": ["session", "step"], "default": "session"})
}

fn variable_value_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"anyOf": [
        {"type": "string"}, {"type": "integer"}, {"type": "number"},
        {"type": "boolean"}, {"type": "array", "items": {}},
        {"type": "object", "additionalProperties": true}, {"type": "null"}
    ]})
}

impl ToolFamily for SessionTools {
    fn server(&self) -> ToolServer {
        let reader = Arc::clone(&self.pool);
        let writer = self.clone();
        ToolServer::new(
            "gobby",
            "Gobby daemon tools",
            vec![
                ToolDefinition::new(
                    "get_variable",
                    "Get a variable (or all variables). Session-scoped by default. Pass scope='step' for the session instance.",
                    move |ctx, request| {
                        let pool = Arc::clone(&reader);
                        async move { get(&pool, ctx, request).await }
                    },
                )
                .read_only(true),
                ToolDefinition::new(
                    "set_variable",
                    "Set a variable. Session-scoped by default. Pass scope='step' for the session instance.",
                    move |ctx, request| {
                        let writer = writer.clone();
                        async move { set(&writer, ctx, request).await }
                    },
                ),
            ],
        )
    }
}

fn refusal(message: impl AsRef<str>) -> Value {
    json!({"success": false, "error": message.as_ref()})
}

fn storage_error(_: impl std::error::Error) -> ToolError {
    ToolError::Failed {
        code: "internal".into(),
        message: "Session variables are unavailable".into(),
    }
}

async fn target(
    pool: &Pool,
    ctx: &ToolContext,
    reference: &str,
) -> Result<Result<Uuid, Value>, ToolError> {
    let (bound, project, run) = match &ctx.caller {
        Some(ToolCaller::Session {
            session_id,
            project_id,
            ..
        }) => (Some(session_id.as_str()), Some(project_id.as_str()), None),
        Some(ToolCaller::Agent {
            session_id,
            project_id,
            agent_run_id,
            ..
        }) => (
            Some(session_id.as_str()),
            Some(project_id.as_str()),
            agent_run_id.as_deref(),
        ),
        Some(
            ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } | ToolCaller::DaemonOwned { .. },
        ) => (None, ctx.project_id.as_deref(), None),
        None => return Ok(Err(refusal("An authenticated caller is required"))),
    };
    let wrong_target = || {
        refusal(format!(
            "session_id '{reference}' is not the authenticated caller's session. Pass your own \
             session; call_tool takes a target session in arguments.session_id."
        ))
    };
    let project = project.and_then(|id| Uuid::parse_str(id).ok());
    let bound = match bound {
        Some(id) => match (Uuid::parse_str(id), project) {
            (Ok(id), Some(project)) => Some((id, project)),
            _ => return Ok(Err(wrong_target())),
        },
        None => None,
    };
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let SessionReference::Found(target) = resolve_session_ref(tx, reference, project).await?
        else {
            return Ok(Err(refusal(format!(
                "session_id '{reference}' not found. Use a session UUID, <project>#N, or local #N reference."
            ))));
        };
        if let Some((id, project)) = bound
            && id != target
        {
            let Some(run) = run.and_then(|id| Uuid::parse_str(id).ok()) else {
                return Ok(Err(wrong_target()));
            };
            let live_child: bool = tx
                .query_one(
                    "SELECT EXISTS (
                         SELECT 1 FROM agent_runs run
                         JOIN sessions child ON child.id = run.child_session_id
                         WHERE run.id = $1 AND child.project_id = $2 AND child.id = $3
                           AND child.agent_run_id = run.id AND run.status IN ('pending', 'running')
                     )",
                    &[&run, &project, &target],
                )
                .await?
                .get(0);
            if !live_child {
                return Ok(Err(wrong_target()));
            }
        }
        Ok(Ok(target))
    })
    .await
    .map_err(storage_error)
}

fn lookup<'a>(variables: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    variables.get(name).or_else(|| {
        let mut keys = name.split('.');
        let first = variables.get(keys.next()?)?;
        keys.try_fold(first, |value, key| value.as_object()?.get(key))
    })
}

async fn get(pool: &Pool, ctx: ToolContext, request: GetVariable) -> Result<Value, ToolError> {
    let session_id = match target(pool, &ctx, &request.session_id).await? {
        Ok(id) => id,
        Err(reply) => return Ok(reply),
    };
    let scope = request.scope;
    let variables = pool
        .transaction(None, async |tx| -> Result<_, SessionVariableError> {
            Ok(match scope {
                Scope::Session => Some(full_layered_variables(tx, session_id).await?),
                Scope::Step => step_variables(tx, session_id).await?,
            })
        })
        .await
        .map_err(storage_error)?;
    let Some(variables) = variables else {
        return Ok(refusal("No agent-step instance found for session"));
    };
    if let Some(name) = request.name.filter(|name| !name.is_empty()) {
        let value = lookup(&variables, &name);
        return Ok(json!({
            "success": true, "session_id": session_id, "scope": scope,
            "variable": name, "exists": value.is_some(), "value": value,
        }));
    }
    if request.brief {
        let mut names: Vec<_> = variables.keys().collect();
        names.sort_unstable();
        return Ok(
            json!({"success": true, "session_id": session_id, "scope": scope, "names": names}),
        );
    }
    Ok(json!({"success": true, "session_id": session_id, "scope": scope, "variables": variables}))
}

async fn set(
    tools: &SessionTools,
    ctx: ToolContext,
    request: SetVariable,
) -> Result<Value, ToolError> {
    let session_id = match target(&tools.pool, &ctx, &request.session_id).await? {
        Ok(id) => id,
        Err(reply) => return Ok(reply),
    };
    // After authorization the resolved target is the calling session for the shared write gate.
    set_variable(
        &tools.pool,
        tools.definitions.as_ref(),
        Some(session_id),
        VariableWrite {
            name: &request.name,
            value: request.value,
            target: session_id,
            scope: request.scope.into(),
        },
    )
    .await
    .map_err(|error| ToolError::Failed {
        code: error.class().as_str().into(),
        message: error.message().into(),
    })
}
