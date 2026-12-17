use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::delivery::delivery_project;
use crate::refresh::{self, RefreshOrigin, RefreshSource};
use crate::registry::{Registry, mutations::Selection};

use super::{domain_error, require_caller};

/// Acquire a refresh from its stored origin in a trusted composition.
pub trait RefreshAcquisition: Send + Sync {
    fn acquire<'a>(
        &'a self,
        origin: &'a RefreshOrigin,
    ) -> Pin<Box<dyn Future<Output = Result<RefreshSource, DomainError>> + Send + 'a>>;
}

#[derive(Clone, Copy)]
enum Mutation {
    Remove,
    Restore,
    Update,
}

pub(super) fn tools(
    registry: &Arc<Registry>,
    refresh: Option<Arc<dyn RefreshAcquisition>>,
) -> [ToolDefinition; 5] {
    let remove = selection_tool(
        registry,
        Mutation::Remove,
        "remove_skill",
        "Soft-delete a skill by name or ID. The skill can be restored later with restore_skill.",
        None,
    );
    let restore = selection_tool(
        registry,
        Mutation::Restore,
        "restore_skill",
        "Restore a soft-deleted skill.",
        None,
    );
    let update = selection_tool(
        registry,
        Mutation::Update,
        "update_skill",
        "Update a skill by refreshing from its source. Returns whether the skill was updated.",
        refresh,
    );
    let project = Arc::clone(registry);
    let installed = Arc::clone(registry);
    [
        remove,
        restore,
        update,
        ToolDefinition::from_input_schema(
            "move_skill_to_project",
            "Move a skill to project scope.",
            json!({"type":"object", "properties": {
                "skill_id":{"type":"string"}, "target_project_id":{"type":"string"}
            }, "required":["skill_id", "target_project_id"]}),
            move |context, arguments| {
                let registry = Arc::clone(&project);
                async move {
                    require_caller(&context)?;
                    let args: MoveToProject = decode(arguments)?;
                    Ok(reply(
                        move_skill(&registry, &args.skill_id, Some(&args.target_project_id)).await,
                    ))
                }
            },
        ),
        ToolDefinition::from_input_schema(
            "move_skill_to_installed",
            "Move a project-scoped skill back to installed scope.",
            json!({"type":"object", "properties": {"skill_id":{"type":"string"}},
                   "required":["skill_id"]}),
            move |context, arguments| {
                let registry = Arc::clone(&installed);
                async move {
                    require_caller(&context)?;
                    let args: MoveToInstalled = decode(arguments)?;
                    Ok(reply(move_skill(&registry, &args.skill_id, None).await))
                }
            },
        ),
    ]
}

fn selection_tool(
    registry: &Arc<Registry>,
    mutation: Mutation,
    name: &'static str,
    description: &'static str,
    refresh: Option<Arc<dyn RefreshAcquisition>>,
) -> ToolDefinition {
    let registry = Arc::clone(registry);
    let properties = if matches!(mutation, Mutation::Restore) {
        json!({"skill_id":{"type":"string"}, "name":{"type":"string"}})
    } else {
        json!({"name":{"type":"string"}, "skill_id":{"type":"string"}})
    };
    ToolDefinition::from_input_schema(
        name,
        description,
        json!({"type":"object", "properties": properties, "required":[]}),
        move |context, arguments| {
            let registry = Arc::clone(&registry);
            let refresh = refresh.clone();
            async move { mutate(&registry, refresh.as_deref(), mutation, context, arguments).await }
        },
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identifier {
    name: Option<String>,
    skill_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveToProject {
    skill_id: String,
    target_project_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveToInstalled {
    skill_id: String,
}

fn decode<T: serde::de::DeserializeOwned>(arguments: Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments)
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))
}

async fn mutate(
    registry: &Registry,
    refresh: Option<&dyn RefreshAcquisition>,
    mutation: Mutation,
    context: ToolContext,
    arguments: Value,
) -> Result<Value, ToolError> {
    require_caller(&context)?;
    let args: Identifier = decode(arguments)?;
    let project = delivery_project(&context).map_err(domain_error)?;
    let selection = Selection {
        id: args.skill_id.as_deref(),
        name: args.name.as_deref(),
        project,
    };
    let result = match mutation {
        Mutation::Remove => registry.remove_selected(selection).await.map(|skill| {
            json!({"success":true, "removed":true, "skill_name":skill.name})
        }),
        Mutation::Restore => registry.restore_selected(selection).await.map(|skill| {
            json!({"success":true, "restored":true, "skill_id":skill.id, "skill_name":skill.name})
        }),
        Mutation::Update => update_skill(registry, refresh, selection).await,
    };
    Ok(reply(result))
}

fn reply(result: Result<Value, DomainError>) -> Value {
    result.unwrap_or_else(|error| json!({"success":false, "error":error.message()}))
}

async fn move_skill(
    registry: &Registry,
    raw_id: &str,
    raw_destination: Option<&str>,
) -> Result<Value, DomainError> {
    let id = uuid(raw_id)?;
    let destination = raw_destination.map(uuid).transpose()?;
    let row = registry.http_move(id, destination).await?;
    let mut result = json!({"success":true, "skill_id":id,
                            "skill_name":row["name"], "source":row["source"]});
    if let Some(destination) = destination {
        result["project_id"] = json!(destination);
    }
    Ok(result)
}

fn uuid(value: &str) -> Result<Uuid, DomainError> {
    Uuid::parse_str(value).map_err(|_| {
        DomainError::new(
            DomainErrorClass::Validation,
            format!("invalid input syntax for type uuid: \"{value}\""),
        )
    })
}

async fn update_skill(
    registry: &Registry,
    refresh: Option<&dyn RefreshAcquisition>,
    selection: Selection<'_>,
) -> Result<Value, DomainError> {
    let (origin, revision) = registry.refresh_selected(selection).await?;
    let source_type = origin
        .source_type
        .as_deref()
        .filter(|kind| !kind.is_empty());
    let reason = match (
        origin.path.as_deref().filter(|path| !path.is_empty()),
        source_type,
    ) {
        (Some(_), Some("local" | "filesystem" | "github")) => None,
        (Some(_), Some(other)) => Some(format!("Unknown source type: {other}")),
        _ => Some("No source path or source type".into()),
    };
    if let Some(reason) = reason {
        return Ok(json!({"success":true, "updated":false, "skipped":true, "skip_reason":reason}));
    }
    let refresh = refresh.ok_or_else(|| {
        DomainError::new(
            DomainErrorClass::Unavailable,
            "Skill refresh source acquisition is unavailable",
        )
    })?;
    let source = refresh.acquire(&origin).await?;
    let updated = refresh::refresh_if_changed(registry.pool(), origin.id, revision, source).await?;
    if updated {
        registry.http_updated(origin.id);
    }
    Ok(json!({"success":true, "updated":updated, "skipped":false, "skip_reason":null}))
}
