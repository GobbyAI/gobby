//! Authenticated MCP mutations and their post-commit file effects.

use std::path::Path;
use std::sync::Arc;

use axum::body::to_bytes;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::presence::Presence;
use gobby_core::workflow_export::ExportKind;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::exports::{Destination, Mutation};
use super::rule_store::RuleRow;
use super::rules::mutations::{self, WriteAuthority};
use super::tools::{caller_project, raised, refused};
use super::variable_store::{self, StoreError, VariableCreate, VariableRow, VariableUpdate};
use super::{RuleServices, exports, rules, variables, views};

#[derive(Deserialize, JsonSchema)]
struct ExportRequest {
    project_path: Option<String>,
    #[serde(default)]
    make_template: bool,
}

#[derive(Deserialize, JsonSchema)]
struct CreateRule {
    name: String,
    definition: Value,
    #[serde(flatten)]
    export: ExportRequest,
}

#[derive(Deserialize, JsonSchema)]
struct UpdateRule {
    name: String,
    definition: Option<Value>,
    description: Option<String>,
    enabled: Option<bool>,
    priority: Option<i32>,
    tags: Option<Vec<String>>,
    #[serde(flatten)]
    export: ExportRequest,
}

#[derive(Deserialize, JsonSchema)]
struct CreateVariable {
    name: String,
    value: Value,
    description: Option<String>,
    #[serde(flatten)]
    export: ExportRequest,
}

#[derive(Deserialize, JsonSchema)]
struct UpdateVariable {
    name: String,
    value: Option<Value>,
    description: Option<String>,
    #[serde(flatten)]
    export: ExportRequest,
}

#[derive(Deserialize, JsonSchema)]
struct DeleteDefinition {
    name: String,
    #[serde(default)]
    force: bool,
}

pub(super) fn definitions(services: &Arc<RuleServices>) -> [ToolDefinition; 6] {
    let create_rules = Arc::clone(services);
    let update_rules = Arc::clone(services);
    let delete_rules = Arc::clone(services);
    let create_variables = Arc::clone(services);
    let update_variables = Arc::clone(services);
    let delete_variables = Arc::clone(services);
    [
        ToolDefinition::new(
            "create_rule",
            "Create a standalone rule and optionally export its YAML.",
            move |ctx, request: CreateRule| {
                let services = Arc::clone(&create_rules);
                async move { create_rule(&services, &ctx, request).await }
            },
        ),
        ToolDefinition::new(
            "update_rule",
            "Update fields on an existing standalone rule.",
            move |ctx, request: UpdateRule| {
                let services = Arc::clone(&update_rules);
                async move { update_rule(&services, &ctx, request).await }
            },
        ),
        ToolDefinition::new(
            "delete_rule",
            "Soft-delete a standalone rule by name.",
            move |ctx, request: DeleteDefinition| {
                let services = Arc::clone(&delete_rules);
                async move { delete_rule(&services, &ctx, request).await }
            },
        ),
        ToolDefinition::new(
            "create_variable",
            "Create a variable definition and optionally export its YAML.",
            move |ctx, request: CreateVariable| {
                let services = Arc::clone(&create_variables);
                async move { create_variable(&services, &ctx, request).await }
            },
        ),
        ToolDefinition::new(
            "update_variable",
            "Update a variable definition by name.",
            move |ctx, request: UpdateVariable| {
                let services = Arc::clone(&update_variables);
                async move { update_variable(&services, &ctx, request).await }
            },
        ),
        ToolDefinition::new(
            "delete_variable",
            "Soft-delete a variable definition by name.",
            move |ctx, request: DeleteDefinition| {
                let services = Arc::clone(&delete_variables);
                async move { delete_variable(&services, &ctx, request).await }
            },
        ),
    ]
}

impl ExportRequest {
    async fn destination(
        &self,
        services: &RuleServices,
        ctx: &ToolContext,
    ) -> Result<Option<Destination>, Value> {
        caller_project(ctx)?;
        let Some(path) = self.project_path.as_deref().filter(|path| !path.is_empty()) else {
            return Ok(if self.make_template {
                Destination::global(services)
            } else {
                None
            });
        };
        let project = exports::project_destination(services, ctx, Path::new(path))
            .await
            .ok_or_else(|| refused("The requested project path is not a verified checkout"))?;
        Ok(project.and_then(|project| {
            if self.make_template {
                Destination::global(services)
            } else {
                Some(project)
            }
        }))
    }
}

async fn refusal(response: rules::Refused) -> Result<Value, ToolError> {
    if response.status().is_server_error() {
        return Err(raised());
    }
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .map_err(|_| raised())?;
    let detail: Value = serde_json::from_slice(&bytes).map_err(|_| raised())?;
    Ok(refused(
        detail["detail"]
            .as_str()
            .unwrap_or("Invalid rule definition"),
    ))
}

fn rule_failure(failure: mutations::Failure) -> Result<Value, ToolError> {
    match failure {
        mutations::Failure::Store => Err(raised()),
        failure => Ok(refused(failure.message())),
    }
}

fn rule_reply(row: &RuleRow, warnings: Vec<Value>) -> Value {
    let rule = if let Ok(body) = row.body() {
        views::detail(row, &body, warnings)
    } else {
        json!({"id": row.id, "name": row.name, "enabled": row.enabled})
    };
    json!({"success": true, "rule": rule})
}

async fn create_rule(
    services: &RuleServices,
    ctx: &ToolContext,
    request: CreateRule,
) -> Result<Value, ToolError> {
    let destination = match request.export.destination(services, ctx).await {
        Ok(destination) => destination,
        Err(error) => return Ok(error),
    };
    if !request.definition.is_object() {
        return Ok(refused("Expected a rule definition object"));
    }
    if let Err(error) = rules::admit_regexes(&request.definition) {
        return Ok(refused(error));
    }
    let mutation = services
        .exports
        .begin(ExportKind::Rule, &request.name)
        .await;
    let (row, _, warnings) =
        match rules::create_row(services, &request.name, &request.definition).await {
            Ok(created) => created,
            Err(error) => return refusal(error).await,
        };
    export_rule(services, &row, mutation, destination).await;
    Ok(rule_reply(&row, warnings))
}

async fn update_rule(
    services: &RuleServices,
    ctx: &ToolContext,
    request: UpdateRule,
) -> Result<Value, ToolError> {
    let caller = match caller_project(ctx) {
        Ok(project) => project,
        Err(error) => return Ok(error),
    };
    let destination = match request.export.destination(services, ctx).await {
        Ok(destination) => destination,
        Err(error) => return Ok(error),
    };
    if let Some(definition) = &request.definition
        && let Err(error) = rules::admit_regexes(definition)
    {
        return Ok(refused(error));
    }
    let fields = Map::from_iter(
        [
            ("definition", request.definition),
            ("description", request.description.map(Value::from)),
            ("enabled", request.enabled.map(Value::from)),
            ("priority", request.priority.map(Value::from)),
            ("tags", request.tags.map(|tags| json!(tags))),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value))),
    );
    let fields = match mutations::update_fields(&request.name, &fields) {
        Ok(fields) => fields,
        Err(error) => return refusal(error).await,
    };
    let mutation = services
        .exports
        .begin(ExportKind::Rule, &request.name)
        .await;
    let (row, warnings) =
        match mutations::update_from_tool(services, &request.name, caller, fields).await {
            Ok(updated) => updated,
            Err(error) => return rule_failure(error),
        };
    export_rule(services, &row, mutation, destination).await;
    Ok(rule_reply(&row, warnings))
}

async fn delete_rule(
    services: &RuleServices,
    ctx: &ToolContext,
    request: DeleteDefinition,
) -> Result<Value, ToolError> {
    let project = match caller_project(ctx) {
        Ok(project) => project,
        Err(error) => return Ok(error),
    };
    let mutation = services
        .exports
        .begin(ExportKind::Rule, &request.name)
        .await;
    let row = match mutations::delete(
        services,
        &request.name,
        project,
        request.force,
        WriteAuthority::Mcp,
    )
    .await
    {
        Ok(row) => row,
        Err(error) => return rule_failure(error),
    };
    if row.tag_names().any(|tag| tag == "user")
        && let Some(destination) = Destination::global(services)
    {
        mutation.finish(destination, None).await;
    }
    Ok(json!({"success": true, "deleted": {"id": row.id, "name": row.name}}))
}

async fn export_rule(
    services: &RuleServices,
    row: &RuleRow,
    mutation: Mutation,
    destination: Option<Destination>,
) {
    let Some(destination) = destination else {
        return;
    };
    if exports::bundled_name(services, ExportKind::Rule, &row.name).await {
        return;
    }
    let Ok(mut body) = row.body() else { return };
    if !exports::exportable_token(body.get("api_token")) {
        return;
    }
    body.extend([
        ("description".into(), json!(row.description)),
        ("enabled".into(), json!(row.enabled)),
        ("priority".into(), json!(row.priority)),
        (
            "sources".into(),
            row.sources
                .as_deref()
                .and_then(|sources| serde_json::from_str::<Vec<String>>(sources).ok())
                .map_or(Value::Null, |sources| json!(sources)),
        ),
    ]);
    let tags = row
        .tags
        .as_ref()
        .filter(|tags| !tags.is_empty())
        .map_or_else(|| json!(["user"]), |tags| json!(tags));
    let document = json!({"tags": tags, "rules": {(row.name.clone()): body}});
    mutation.finish(destination, Some(document)).await;
}

#[derive(Debug)]
enum VariableFailure {
    Refused(String),
    Store(StoreError),
}

impl From<StoreError> for VariableFailure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<gobby_core::postgres_pool::TransactionError> for VariableFailure {
    fn from(error: gobby_core::postgres_pool::TransactionError) -> Self {
        Self::Store(error.into())
    }
}

fn variable_failure(failure: VariableFailure, name: &str) -> Result<Value, ToolError> {
    match failure {
        VariableFailure::Refused(message) => Ok(refused(message)),
        VariableFailure::Store(StoreError::NotFound) => {
            Ok(refused(format!("Variable '{name}' not found")))
        }
        VariableFailure::Store(StoreError::Conflict) => {
            Ok(refused(format!("Variable '{name}' already exists")))
        }
        VariableFailure::Store(_) => Err(raised()),
    }
}

fn tagged(row: &VariableRow, tag: &str) -> bool {
    row.tags
        .as_ref()
        .is_some_and(|tags| tags.iter().any(|value| value == tag))
}

async fn create_variable(
    services: &RuleServices,
    ctx: &ToolContext,
    request: CreateVariable,
) -> Result<Value, ToolError> {
    let destination = match request.export.destination(services, ctx).await {
        Ok(destination) => destination,
        Err(error) => return Ok(error),
    };
    if let Err(error) = variables::check_name(&request.name) {
        return Ok(refused(error.detail(&request.name).1));
    }
    let input = VariableCreate {
        name: request.name,
        project_id: None,
        description: request.description,
        enabled: true,
        value: request.value,
        tags: Some(vec!["user".into()]),
    };
    let mutation = services
        .exports
        .begin(ExportKind::Variable, &input.name)
        .await;
    let result = services.pool().transaction(None, async |txn| {
        if let Some(existing) = variable_store::global_by_name(txn, &input.name).await? {
            if tagged(&existing, "gobby") {
                return Err(VariableFailure::Refused(format!("Variable '{}' conflicts with a bundled gobby template. Choose a different name.", input.name)));
            }
            return Err(StoreError::Conflict.into());
        }
        Ok(variable_store::replace(txn, &input).await?.variable)
    }).await;
    let row = match result {
        Ok(row) => row,
        Err(error) => return variable_failure(error, &input.name),
    };
    export_variable(services, &row, mutation, destination).await;
    Ok(json!({"success": true, "variable": row.summary()}))
}

async fn update_variable(
    services: &RuleServices,
    ctx: &ToolContext,
    request: UpdateVariable,
) -> Result<Value, ToolError> {
    let destination = match request.export.destination(services, ctx).await {
        Ok(destination) => destination,
        Err(error) => return Ok(error),
    };
    if let Err(error) = variables::check_name(&request.name) {
        return Ok(refused(error.detail(&request.name).1));
    }
    let fields = VariableUpdate {
        value: request.value.map_or(Presence::Absent, Presence::Value),
        description: request.description.map(Some),
        ..VariableUpdate::default()
    };
    let mutation = services
        .exports
        .begin(ExportKind::Variable, &request.name)
        .await;
    let result = services
        .pool()
        .transaction(None, async |txn| {
            let row = variable_store::lock_global_name(txn, &request.name).await?;
            if fields.is_empty() {
                return Ok::<_, VariableFailure>(row);
            }
            Ok(variable_store::update_locked(txn, &row.id, &fields)
                .await?
                .variable)
        })
        .await;
    let row = match result {
        Ok(row) => row,
        Err(error) => return variable_failure(error, &request.name),
    };
    if !fields.is_empty() {
        export_variable(services, &row, mutation, destination).await;
    }
    Ok(json!({"success": true, "variable": row.summary()}))
}

async fn delete_variable(
    services: &RuleServices,
    ctx: &ToolContext,
    request: DeleteDefinition,
) -> Result<Value, ToolError> {
    if let Err(error) = caller_project(ctx) {
        return Ok(error);
    }
    let mutation = services
        .exports
        .begin(ExportKind::Variable, &request.name)
        .await;
    let result = services.pool().transaction(None, async |txn| {
        let row = variable_store::lock_global_name(txn, &request.name).await?;
        if tagged(&row, "gobby") && !request.force {
            return Err(VariableFailure::Refused(format!("Variable '{}' is bundled and will be re-created on restart. Use force=True to delete anyway.", row.name)));
        }
        variable_store::delete_locked(txn, &row.id).await?;
        Ok(row)
    }).await;
    let row = match result {
        Ok(row) => row,
        Err(error) => return variable_failure(error, &request.name),
    };
    if tagged(&row, "user")
        && let Some(destination) = Destination::global(services)
    {
        mutation.finish(destination, None).await;
    }
    Ok(json!({"success": true, "deleted": {"id": row.id, "name": row.name}}))
}

async fn export_variable(
    services: &RuleServices,
    row: &VariableRow,
    mutation: Mutation,
    destination: Option<Destination>,
) {
    let Some(destination) = destination else {
        return;
    };
    if exports::bundled_name(services, ExportKind::Variable, &row.name).await {
        return;
    }
    let document = json!({"name": row.name, "type": "variable", "variable": row.name, "value": row.value, "description": row.description});
    mutation.finish(destination, Some(document)).await;
}
