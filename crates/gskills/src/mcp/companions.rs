use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::delivery::{DeliveryTool, ReferenceRequest, delivery_project};
use crate::files::FileQuery;
use crate::registry::Registry;

use super::{deliver_page, domain_error, require_caller};

pub(super) fn tools(registry: &Arc<Registry>) -> [ToolDefinition; 2] {
    let reference = Arc::clone(registry);
    let manifest = Arc::clone(registry);
    [
        ToolDefinition::from_input_schema(
            "get_skill_file",
            "Get one exact skill file using a brief projection by default. Follow next_cursor until null.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "name": {"type": "string"},
                    "skill_id": {"type": "string"},
                    "cursor": {"type": "string"},
                    "brief": {"type": "boolean", "default": true},
                },
                "required": [],
            }),
            move |context, request| {
                let registry = Arc::clone(&reference);
                async move { deliver_reference(&registry, context, request).await }
            },
        ),
        ToolDefinition::from_input_schema(
            "get_skill_files",
            "List one byte-bounded page of skill files. Continue with the returned next_after_path value.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "skill_id": {"type": "string"},
                    "path_prefix": {"type": "string"},
                    "file_type": {"type": "string"},
                    "after_path": {"type": "string"},
                },
                "required": [],
            }),
            move |context, request| {
                let registry = Arc::clone(&manifest);
                async move { deliver_manifest(&registry, context, request).await }
            },
        )
        .read_only(true),
    ]
}

async fn deliver_reference(
    registry: &Registry,
    context: ToolContext,
    request: Value,
) -> Result<Value, ToolError> {
    let lookup = ReferenceRequest::deserialize(&request)
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
    require_caller(&context)?;
    let snapshot = registry
        .delivery_reference_snapshot(&context, &lookup)
        .await
        .map_err(domain_error)?;
    Ok(deliver_page(
        registry,
        &context,
        snapshot,
        DeliveryTool::Reference,
        &request,
    )
    .await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestRequest {
    name: Option<String>,
    skill_id: Option<String>,
    path_prefix: Option<String>,
    file_type: Option<String>,
    after_path: Option<String>,
}

async fn deliver_manifest(
    registry: &Registry,
    context: ToolContext,
    request: Value,
) -> Result<Value, ToolError> {
    let lookup = ManifestRequest::deserialize(request)
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
    require_caller(&context)?;
    let name = lookup.name.as_deref().filter(|name| !name.is_empty());
    let skill_id = lookup.skill_id.as_deref().filter(|id| !id.is_empty());
    let Some(identity) = skill_id.or(name) else {
        return Ok(
            json!({"success": false, "error_code": "invalid_request", "message": "Either name or skill_id is required"}),
        );
    };
    // Python's manifest compares the stored ID as text before trying the name.
    let id = skill_id.and_then(|text| {
        Uuid::parse_str(text)
            .ok()
            .filter(|id| id.to_string() == text)
    });
    let project = delivery_project(&context).map_err(domain_error)?;
    let page = registry
        .file_page_for_lookup(
            project,
            id,
            name,
            FileQuery {
                path_prefix: lookup.path_prefix.as_deref(),
                file_type: lookup.file_type.as_deref(),
                after_path: lookup.after_path.as_deref(),
            },
        )
        .await
        .map_err(domain_error)?;
    match page {
        Some(Value::Object(mut page)) => {
            page.remove("success");
            Ok(json!({"success": true, "result": page}))
        }
        Some(_) => Err(ToolError::Failed {
            code: "INTERNAL".into(),
            message: "Invalid skill file page".into(),
        }),
        None => Ok(
            json!({"success": false, "error_code": "not_found", "message": format!("Skill not found: {identity}")}),
        ),
    }
}
