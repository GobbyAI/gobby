//! Native read-only tools over the existing spawn decisions and preview composer.

mod checkout;
mod workflow;

use std::sync::Arc;

use gobby_agents::spawn_eligibility::{
    MAX_AGENT_DEPTH, SpawnParent, SpawnSlotScope, can_spawn_agent,
};
use gobby_agents::spawn_launch_model::LaunchFallback;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use gobby_templates::{Definition, DefinitionReadError, resolve_definition};
use serde_json::{Number, Value, json};
use uuid::Uuid;

use crate::agent_spawn_facts::{ParentFacts, active_spawn_counts, resolve_parent, slot_cap};
use crate::agent_spawn_preview::{SpawnPreviewAgent, SpawnPreviewInput, read_spawn_preview};

use super::{PreviewCapabilities, execution_error, normalize_success};

pub(super) fn tools(pool: Arc<Pool>, capabilities: PreviewCapabilities) -> [ToolDefinition; 2] {
    let eligibility_pool = Arc::clone(&pool);
    [
        ToolDefinition::from_input_schema(
            "can_spawn_agent",
            "Check if an agent can be spawned. Defaults to checking for the current session. Accepts #N, N, UUID, or prefix for session_id.",
            json!({"type": "object", "properties": {"parent_session_id": {"type": "string"}}, "required": []}),
            move |ctx, args| {
                let pool = Arc::clone(&eligibility_pool);
                async move { eligibility(&pool, &ctx, &args).await }
            },
        )
        .read_only(true),
        ToolDefinition::from_input_schema(
            "evaluate_spawn",
            "Dry-run evaluation of spawn_agent. Defaults parent_session_id to current session.",
            json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string", "default": "default"},
                    "workflow": {"type": "string"},
                    "task_id": {"type": "string"},
                    "checkout_mode": {"type": "string"},
                    "provider": {"type": "string"},
                    "model": {"type": "string"},
                    "branch_name": {"type": "string"},
                    "base_branch": {"type": "string"},
                    "parent_session_id": {"type": "string"},
                    "project_path": {"type": "string"},
                },
                "required": [],
            }),
            move |ctx, args| preview(Arc::clone(&pool), capabilities.clone(), ctx, args),
        )
        .read_only(true),
    ]
}

fn argument<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args[name].as_str().filter(|value| !value.is_empty())
}

fn parent_reference<'a>(ctx: &'a ToolContext, args: &'a Value) -> Option<&'a str> {
    argument(args, "parent_session_id").or(ctx.session_id.as_deref().filter(|id| !id.is_empty()))
}

fn context_project(ctx: &ToolContext) -> Option<Uuid> {
    ctx.project_id.as_deref().and_then(|id| id.parse().ok())
}

async fn eligibility(pool: &Pool, ctx: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    let Some(reference) = parent_reference(ctx, args) else {
        return can_spawn_agent(
            SpawnParent::NoContext,
            MAX_AGENT_DEPTH,
            None,
            async |_, _| {
                Err(execution_error(
                    "Spawn slot counts require a parent session".into(),
                ))
            },
        )
        .await;
    };
    let project = context_project(ctx);
    pool.read_snapshot(async |tx| {
        let parent = resolve_parent(tx, reference, project).await?;
        let id = reference.parse().unwrap_or_default();
        let parent_state = match &parent {
            Ok(Some(parent)) => SpawnParent::Present {
                id: parent.id,
                depth: parent.depth,
            },
            Ok(None) => SpawnParent::Missing(id),
            Err(reason) => SpawnParent::Unresolved(reason),
        };
        let scope = match (project, &parent) {
            (Some(project_id), Ok(Some(parent))) if parent.depth_check().is_ok() => {
                Some(SpawnSlotScope {
                    project_id,
                    cap: slot_cap(tx).await?,
                })
            }
            _ => None,
        };
        can_spawn_agent(
            parent_state,
            MAX_AGENT_DEPTH,
            scope,
            async |project, parent| active_spawn_counts(tx, project, parent).await,
        )
        .await
    })
    .await
    .map(normalize_success)
    .map_err(read_error)
}

async fn preview(
    pool: Arc<Pool>,
    capabilities: PreviewCapabilities,
    ctx: ToolContext,
    args: Value,
) -> Result<Value, ToolError> {
    let reference = parent_reference(&ctx, &args);
    let caller_project = context_project(&ctx);
    let parent = if let Some(reference) = reference {
        pool.read_snapshot(async |tx| resolve_parent(tx, reference, caller_project).await)
            .await
            .map_err(read_error)?
            .ok()
            .flatten()
    } else {
        None
    };
    let project = checkout::read_project(
        &pool,
        &ctx,
        parent.as_ref(),
        // Python strips the path first, so one of only whitespace names no path.
        argument(&args, "project_path")
            .map(|path| {
                path.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
            })
            .filter(|path| !path.is_empty()),
    )
    .await
    .map_err(read_error)?;
    let project_id = project.id;
    let name = args["agent"].as_str().unwrap_or("default");
    let definition = pool
        .read_snapshot(async |tx| {
            Ok::<_, TransactionError>(resolve_definition(tx, name, project_id).await)
        })
        .await
        .map_err(read_error)?
        .map_err(definition_error)?;
    let definition = match definition {
        Definition::Found(found) => Some(found.body),
        Definition::Missing | Definition::Invalid if name == "default" => {
            AgentDefinitionBody::validate(
                json!({"name": name, "workflows": {}}),
                InputMode::IgnoreExtras,
            )
            .ok()
        }
        Definition::Missing | Definition::Invalid => None,
    };
    let body = definition.as_ref().map(AgentDefinitionBody::normalized);
    let mut input = SpawnPreviewInput {
        agent_name: name,
        explicit_provider: args["provider"].as_str(),
        explicit_model: args["model"].as_str(),
        parent_source: parent.as_ref().map(|facts| facts.source.as_str()),
        agent: None,
    };
    let Some(body) = body else {
        return read_spawn_preview(&pool, capabilities.current(), project_id, input)
            .await
            .map_err(preview_error);
    };
    let depth = reference.map(|reference| {
        parent.as_ref().map_or_else(
            || Err(format!("Parent session {reference} not found")),
            ParentFacts::depth_check,
        )
    });
    let workflow =
        match argument(&args, "workflow").or_else(|| argument(&body["workflows"], "pipeline")) {
            Some(name) => Some(workflow::read(&pool, project_id, name).await?),
            None => None,
        };
    let checkout_mode = argument(&args, "checkout_mode")
        .or_else(|| argument(body, "checkout_mode"))
        .unwrap_or("none");
    let isolation = checkout::read_isolation(
        Arc::clone(&pool),
        project,
        checkout_mode,
        argument(&args, "branch_name"),
    )
    .await
    .map_err(read_error)?;
    let fallbacks = body["fallbacks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(LaunchFallback {
                provider: entry["provider"].as_str()?,
                model: entry["model"].as_str()?,
                effort: entry["reasoning_effort"].as_str(),
            })
        })
        .collect::<Vec<_>>();
    input.agent = Some(SpawnPreviewAgent {
        name: body["name"].as_str().unwrap_or(name),
        supports_spawn: body["surfaces"]
            .as_array()
            .is_some_and(|surfaces| surfaces.iter().any(|surface| surface == "spawn")),
        // Python's dry run resolves inherit without a CLI source before selecting the launch model.
        provider: body["provider"].as_str().map(|provider| {
            if provider == "inherit" {
                "claude"
            } else {
                provider
            }
        }),
        model: body["model"].as_str(),
        reasoning_effort: body["reasoning_effort"].as_str(),
        reasoning_required: body["reasoning_required"].as_bool().unwrap_or(false),
        fallbacks: &fallbacks,
        checkout_mode,
        timeout: body["timeout"]
            .as_number()
            .filter(|number| number.as_f64() != Some(0.0))
            .cloned()
            .unwrap_or_else(|| Number::from(0)),
        workflow: workflow.as_ref().map(workflow::Facts::evaluation),
        branch_name: isolation.branch(),
        isolation_diagnostics: isolation.diagnostics(checkout_mode),
        depth: depth
            .as_ref()
            .map(|result| result.as_ref().copied().map_err(String::as_str)),
        // The served native worker runtime is configured on Unix, even while it reconnects.
        terminal_available: cfg!(unix),
    });
    read_spawn_preview(&pool, capabilities.current(), project_id, input)
        .await
        .map_err(preview_error)
}

fn read_error(_: TransactionError) -> ToolError {
    execution_error("Could not read spawn facts from the Gobby PostgreSQL hub".into())
}

fn definition_error(error: DefinitionReadError) -> ToolError {
    execution_error(error.to_string())
}

fn preview_error(error: gobby_ai::providers::capabilities::ProviderCatalogReadError) -> ToolError {
    execution_error(error.to_string())
}
