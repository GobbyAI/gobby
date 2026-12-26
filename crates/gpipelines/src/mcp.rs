//! Dormant MCP tools for pipeline definitions.

pub mod executions;

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::json::Json;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolServer};
use gobby_core::pyyaml::{KeyOrder, safe_dump};
use gobby_runtime::pystr;
use gobby_templates::decode_definition_yaml_bounded;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::normalize;
use crate::resolve::{discover, resolve};
use crate::store::{
    CreateDefinition, DefinitionPatch, DefinitionSource, ListDefinitions, PipelineDefinitionRow,
    PipelineStore,
};

// Match definition HTTP import's 2 MiB decoded allowance for the same YAML input.
const MAX_DECODED_YAML_BYTES: usize = 2 * 1024 * 1024;

/// Definition tools composed into a caller-supplied registry.
pub struct PipelineDefinitionTools {
    store: Arc<PipelineStore>,
}

impl PipelineDefinitionTools {
    pub fn new(store: Arc<PipelineStore>) -> Self {
        Self { store }
    }

    fn tool(
        &self,
        action: Action,
        name: &'static str,
        description: &'static str,
        schema: Value,
        read_only: bool,
    ) -> ToolDefinition {
        let store = Arc::clone(&self.store);
        ToolDefinition::from_input_schema(name, description, schema, move |context, args| {
            let store = Arc::clone(&store);
            async move {
                let result = if context.caller.is_some() {
                    action.call(&store, &context, &args).await
                } else {
                    Err("Pipeline definition tools require a verified caller".into())
                };
                Ok(result.unwrap_or_else(|error| json!({"success": false, "error": error})))
            }
        })
        .read_only(read_only)
    }
}

impl ToolFamily for PipelineDefinitionTools {
    fn server(&self) -> ToolServer {
        let optional_text =
            json!({"anyOf": [{"type": "string"}, {"type": "null"}], "default": null});
        let selector = json!({"name": optional_text, "definition_id": optional_text});
        let mut update = selector.clone();
        update["description"] = optional_text.clone();
        update["enabled"] =
            json!({"anyOf": [{"type": "boolean"}, {"type": "null"}], "default": null});
        update["version"] = optional_text.clone();
        update["tags"] = json!({
            "anyOf": [{"type": "array", "items": {"type": "string"}}, {"type": "null"}],
            "default": null,
        });
        update["yaml_content"] = optional_text.clone();
        let mut delete = selector.clone();
        delete["force"] = json!({"type": "boolean", "default": false});
        delete["project_path"] = optional_text.clone();
        let tools = vec![
            self.tool(
                Action::List,
                "list_pipelines",
                "List available pipeline definitions from project and global directories.",
                input_schema(json!({"tag": optional_text}), &[]),
                true,
            ),
            self.tool(
                Action::Get,
                "get_pipeline",
                "Get details about a specific pipeline definition including steps and inputs.",
                input_schema(json!({"name": {"type": "string"}}), &["name"]),
                true,
            ),
            self.tool(
                Action::Create,
                "create_pipeline",
                "Create a pipeline definition from YAML content. YAML must have type: pipeline.",
                input_schema(
                    json!({"yaml_content": {"type": "string"}, "project_id": optional_text}),
                    &["yaml_content"],
                ),
                false,
            ),
            self.tool(
                Action::Update,
                "update_pipeline",
                "Update a pipeline definition by name or ID. Accepts field updates and/or full YAML replacement.",
                input_schema(update, &[]),
                false,
            ),
            self.tool(
                Action::Delete,
                "delete_pipeline",
                "Delete a pipeline definition by name or ID. Bundled definitions are protected unless force=True.",
                input_schema(delete, &[]),
                false,
            ),
            self.tool(
                Action::Export,
                "export_pipeline",
                "Export a pipeline definition as YAML content.",
                input_schema(selector, &[]),
                true,
            ),
        ];
        ToolServer::new(
            "gobby-workflows",
            gobby_templates::mcp::WORKFLOWS_SERVER_DESCRIPTION,
            tools,
        )
    }
}

fn input_schema(properties: Value, required: &[&str]) -> Value {
    let mut schema =
        json!({"type": "object", "properties": properties, "additionalProperties": false});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

#[derive(Clone, Copy)]
enum Action {
    List,
    Get,
    Create,
    Update,
    Delete,
    Export,
}

impl Action {
    async fn call(
        self,
        store: &PipelineStore,
        context: &ToolContext,
        args: &Value,
    ) -> Result<Value, String> {
        match self {
            Self::List => list(store, project_context(context)?, args["tag"].as_str()).await,
            Self::Get => {
                let name = required_text(args, "name")?;
                get(store, project_context(context)?, name).await
            }
            Self::Create => create(store, args).await,
            Self::Update => update(store, &selected(store, args).await?, args).await,
            Self::Delete => {
                delete(store, &selected(store, args).await?, args["force"] == true).await
            }
            Self::Export => export(selected(store, args).await?),
        }
    }
}

fn project_context(context: &ToolContext) -> Result<Option<Uuid>, String> {
    let caller_project = match &context.caller {
        Some(ToolCaller::Agent { project_id, .. } | ToolCaller::Session { project_id, .. }) => {
            Some(project_id.as_str())
        }
        Some(ToolCaller::DaemonOwned { launcher }) => {
            launcher.run_fact().map(|fact| fact.project_id())
        }
        _ => None,
    };
    context
        .project_id
        .as_deref()
        .or(caller_project)
        .map(|project| Uuid::parse_str(project).map_err(|_| "Invalid project context".into()))
        .transpose()
}

async fn list(
    store: &PipelineStore,
    project_id: Option<Uuid>,
    tag: Option<&str>,
) -> Result<Value, String> {
    let rows = store
        .list(ListDefinitions {
            project_id,
            enabled: Some(true),
            ..ListDefinitions::default()
        })
        .await
        .map_err(|_| "Internal error during pipeline discovery".to_owned())?;
    let pipelines: Vec<_> = discover(&rows, project_id)
        .into_iter()
        .filter(|entry| {
            tag.is_none_or(|tag| {
                entry.definition["tags"]
                    .as_array()
                    .is_some_and(|tags| tags.iter().any(|value| value == tag))
            })
        })
        .map(|entry| {
            let model = entry.definition;
            json!({
                "name": entry.name,
                "description": model["description"],
                "is_project": entry.is_project,
                "path": format!("db:/{}", entry.id),
                "priority": model["priority"],
                "step_count": model["steps"].as_array().map_or(0, Vec::len),
            })
        })
        .collect();
    Ok(json!({"success": true, "count": pipelines.len(), "pipelines": pipelines}))
}

async fn get(store: &PipelineStore, project_id: Option<Uuid>, name: &str) -> Result<Value, String> {
    let rows = store
        .list(ListDefinitions {
            project_id,
            ..ListDefinitions::default()
        })
        .await
        .map_err(message)?;
    let model = resolve(&rows, name, project_id)
        .map_err(message)?
        .ok_or_else(|| format!("Pipeline '{name}' not found"))?;
    let steps: Vec<_> = model["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|step| json!({"id": step["id"], "exec": step["exec"], "prompt": step["prompt"], "mcp": step["mcp"]}))
        .collect();
    Ok(json!({
        "success": true,
        "name": model["name"],
        "type": "pipeline",
        "description": model["description"],
        "version": model["version"],
        "enabled": model["enabled"],
        "inputs": model["inputs"],
        "outputs": model["outputs"],
        "expose_as_tool": model["expose_as_tool"],
        "steps": steps,
    }))
}

async fn selected(store: &PipelineStore, args: &Value) -> Result<PipelineDefinitionRow, String> {
    if let Some(id) = args["definition_id"].as_str().filter(|id| !id.is_empty()) {
        let id = Uuid::parse_str(id).map_err(|_| "Invalid definition_id".to_owned())?;
        return store.get(id, false).await.map_err(message);
    }
    let name = args["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "Either 'name' or 'definition_id' is required".to_owned())?;
    store
        .get_by_name(name, None, false)
        .await
        .map_err(message)?
        .ok_or_else(|| format!("Pipeline '{name}' not found"))
}

async fn create(store: &PipelineStore, args: &Value) -> Result<Value, String> {
    let raw = decode_yaml(required_text(args, "yaml_content")?, "YAML parse error")?;
    let model = validate(&raw, "Validation failed")?;
    let name = required_text(&model, "name")?.to_owned();
    let project_id = args["project_id"]
        .as_str()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| "Import failed: invalid project_id".to_owned())?;
    if let Some(row) = store
        .get_by_name(&name, project_id, false)
        .await
        .map_err(message)?
    {
        return Err(format!(
            "Definition '{name}' already exists (id={}). Use update_pipeline to modify it.",
            row.id
        ));
    }
    let description = raw.get("description").map_or_else(
        || Some(String::new()),
        |value| value.as_str().map(str::to_owned),
    );
    let row = store
        .create(CreateDefinition {
            project_id,
            name,
            description,
            enabled: model["enabled"] == true,
            version: raw
                .get("version")
                .map_or_else(|| "1.0".into(), python_string),
            definition_json: raw,
            canvas_json: None,
            source: DefinitionSource::Custom,
            tags: Some(vec!["user".into()]),
        })
        .await
        .map_err(|error| format!("Import failed: {}", error.message()))?;
    Ok(summary(&row))
}

async fn update(
    store: &PipelineStore,
    row: &PipelineDefinitionRow,
    args: &Value,
) -> Result<Value, String> {
    let mut patch = DefinitionPatch::default();
    if let Some(text) = args["yaml_content"].as_str() {
        let raw = decode_yaml(text, "YAML validation failed")?;
        validate(&raw, "YAML validation failed")?;
        patch.description = raw
            .get("description")
            .map(|value| value.as_str().map(str::to_owned));
        patch.version = raw.get("version").map(python_string);
        patch.enabled = raw.get("enabled").map(|value| match value {
            Value::String(value) => !value.is_empty(),
            Value::Number(value) => value.as_f64() != Some(0.0),
            _ => value == true,
        });
        patch.definition_json = Some(raw);
    }
    if let Some(description) = args["description"].as_str() {
        patch.description = Some(Some(description.to_owned()));
    }
    if let Some(enabled) = args["enabled"].as_bool() {
        patch.enabled = Some(enabled);
    }
    if let Some(version) = args["version"].as_str() {
        patch.version = Some(version.to_owned());
    }
    if let Some(tags) = args["tags"].as_array() {
        let tags = tags
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        patch.tags = Some(Some(tags));
    }
    if patch.definition_json.is_none()
        && patch.description.is_none()
        && patch.enabled.is_none()
        && patch.version.is_none()
        && patch.tags.is_none()
    {
        return Err("No fields to update".into());
    }
    let updated = store
        .update_from_mcp(row.id, patch)
        .await
        .map_err(|error| format!("Update failed: {}", error.message()))?;
    Ok(summary(&updated))
}

async fn delete(
    store: &PipelineStore,
    row: &PipelineDefinitionRow,
    force: bool,
) -> Result<Value, String> {
    if !store
        .delete_from_mcp(row.id, force)
        .await
        .map_err(message)?
    {
        return Err(format!("Failed to delete definition '{}'", row.name));
    }
    Ok(json!({"success": true, "deleted": {"id": row.id, "name": row.name}}))
}

fn export(row: PipelineDefinitionRow) -> Result<Value, String> {
    let Value::Object(mut payload) = row.definition_json else {
        return Err("Pipeline definition must be an object".into());
    };
    payload.entry("name").or_insert_with(|| json!(row.name));
    payload.entry("type").or_insert_with(|| json!("pipeline"));
    payload
        .entry("version")
        .or_insert_with(|| json!(row.version));
    payload.insert("enabled".into(), json!(row.enabled));
    if let Some(description) = row.description {
        payload
            .entry("description")
            .or_insert_with(|| json!(description));
    }
    let yaml = safe_dump(&Json::from(&Value::Object(payload)), KeyOrder::Insertion);
    Ok(json!({"success": true, "name": row.name, "yaml_content": yaml}))
}

fn decode_yaml(text: &str, prefix: &str) -> Result<Value, String> {
    decode_definition_yaml_bounded(text, MAX_DECODED_YAML_BYTES)
        .map_err(|error| format!("{prefix}: {error}"))
}

fn validate(raw: &Value, prefix: &str) -> Result<Value, String> {
    if raw.get("name").is_none() {
        return Err(format!(
            "{prefix}: Invalid YAML: must be a mapping with a 'name' field"
        ));
    }
    if raw["type"] != "pipeline" {
        return Err(format!("{prefix}: YAML must have 'type: pipeline'"));
    }
    normalize(raw.clone()).map_err(|error| format!("{prefix}: {}", error.message()))
}

fn required_text<'a>(args: &'a Value, field: &str) -> Result<&'a str, String> {
    args[field]
        .as_str()
        .ok_or_else(|| format!("{field} is required"))
}

fn python_string(value: &Value) -> String {
    pystr::str_of(&Json::from(value))
}

fn message(error: DomainError) -> String {
    error.message().to_owned()
}

fn summary(row: &PipelineDefinitionRow) -> Value {
    let source = match row.source {
        DefinitionSource::Installed => "installed",
        DefinitionSource::Custom => "custom",
        DefinitionSource::Project => "project",
    };
    json!({"success": true, "definition": {
        "id": row.id,
        "name": row.name,
        "description": row.description,
        "version": row.version,
        "enabled": row.enabled,
        "source": source,
        "tags": row.tags,
        "project_id": row.project_id,
    }})
}
