//! The agent-definition tools of the `gobby-workflows` server
//! (`src/gobby/mcp_proxy/tools/workflows/__init__.py:456-631`, `_agents.py`), over the rows
//! [`crate::definition_store`] reads and writes.
//!
//! Each tool answers as Python's registry hands its result on: the answer without its `success`
//! key, a refusal as a failed answer, and an exception as an execution error. The call's project
//! scopes every lookup by name. The production composer contributes the family when serve supplies
//! the resolved Gobby home. Compiled dispatch uses Proxy.
//!
//! [`crate::auto_export`] writes and removes the YAML files of the rows these tools change.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::agent_model::{
    AgentDefinitionBody, InputMode, ValidationIssue, normalized_step_workflow,
};
use crate::auto_export::{self, ExportArgs};
use crate::definition_store::{self, Edit, ReadFailed, StoredRow, WriteFailed};
use crate::definition_writes::{
    BODY, edit_body, edit_rules, edit_variables, new_row, validation_text,
};
use crate::http::RegexExtractor;
use crate::sync::BUNDLED_TAG;

const STEP_WORKFLOW: &str = "AgentStepWorkflowBody";

/// The description used by contributors to the shared workflow tool server.
pub const WORKFLOWS_SERVER_DESCRIPTION: &str =
    "Workflow management - list, activate, status, transition, end";

/// The tools over `pool`. `extract` reads the regexes a definition's strings carry, for the
/// writes' length cap. `home` is the Gobby home, which a template is exported to.
pub fn family(pool: Arc<Pool>, extract: RegexExtractor, home: PathBuf) -> Box<dyn ToolFamily> {
    Box::new(AgentTools {
        pool,
        extract,
        home,
    })
}

#[derive(Clone)]
struct AgentTools {
    pool: Arc<Pool>,
    extract: RegexExtractor,
    home: PathBuf,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("required" = []))]
struct ListArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "bool")]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    surface_filter: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct GetArgs {
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct CreateArgs {
    name: String,
    #[schemars(schema_with = "object")]
    definition: Map<String, Value>,
    #[serde(flatten)]
    export: ExportArgs,
}

#[derive(Deserialize, JsonSchema)]
struct ToggleArgs {
    name: String,
    enabled: bool,
}

#[derive(Deserialize, JsonSchema)]
struct DeleteArgs {
    name: String,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize, JsonSchema)]
struct RulesArgs {
    name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(schema_with = "array")]
    add: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(schema_with = "array")]
    remove: Vec<Value>,
    #[serde(flatten)]
    export: ExportArgs,
}

#[derive(Deserialize, JsonSchema)]
struct VariablesArgs {
    name: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(schema_with = "object")]
    set_vars: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(schema_with = "array")]
    remove: Vec<Value>,
    #[serde(flatten)]
    export: ExportArgs,
}

#[derive(Deserialize, JsonSchema)]
struct StepWorkflowArgs {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "object")]
    step_workflow: Option<Value>,
    #[serde(default)]
    clear_step_workflow: bool,
    #[serde(flatten)]
    export: ExportArgs,
}

/// Python's schema of a `list`, which names no item type.
fn array(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "array"})
}

/// Python's schema of a `dict`.
fn object(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "object"})
}

impl AgentTools {
    fn tool<Req, Fut>(
        &self,
        name: &'static str,
        description: &'static str,
        brief: &'static str,
        handler: fn(Self, ToolContext, Req) -> Fut,
    ) -> ToolDefinition
    where
        Req: DeserializeOwned + JsonSchema + Send + 'static,
        Fut: Future<Output = Result<Value, ToolError>> + Send + 'static,
    {
        let tools = self.clone();
        ToolDefinition::new(name, description, move |context, args| {
            handler(tools.clone(), context, args)
        })
        .brief(brief)
    }

    /// A tool that changes definitions: a caller the writes do not admit is refused before the
    /// handler runs.
    fn write<Req, Fut>(
        &self,
        name: &'static str,
        description: &'static str,
        brief: &'static str,
        handler: fn(Self, ToolContext, Req) -> Fut,
    ) -> ToolDefinition
    where
        Req: DeserializeOwned + JsonSchema + Send + 'static,
        Fut: Future<Output = Result<Value, ToolError>> + Send + 'static,
    {
        let tools = self.clone();
        ToolDefinition::new(name, description, move |context: ToolContext, args| {
            let tools = tools.clone();
            async move {
                if !may_write(context.caller.as_ref()) {
                    return Ok(json!({
                        "success": false,
                        "error_code": "forbidden",
                        "error": "Agent API tokens cannot modify agent definitions",
                    }));
                }
                handler(tools, context, args).await
            }
        })
        .brief(brief)
    }

    /// The live row `name` resolves to in the call's project, its own row before the global one.
    async fn find(
        &self,
        context: &ToolContext,
        name: &str,
    ) -> Result<Option<StoredRow>, ToolError> {
        let project_id = context.project_id.as_deref();
        Ok(definition_store::get_by_name(&self.pool, name, project_id).await?)
    }

    /// Exports a row its write has committed.
    async fn export(&self, row: &StoredRow, args: ExportArgs) {
        auto_export::export(&self.pool, &self.home, row, args).await;
    }
}

/// Whether a caller may change definitions. Python refuses a request that names an agent
/// principal (`__init__.py:227-238`), and binds none for work the daemon owns, whatever caller
/// launched it (`servers/routes/mcp/endpoints/compat.py:471-499`,
/// `workflows/pipeline/handlers.py:20-68`). A call with no verified caller is refused.
fn may_write(caller: Option<&ToolCaller>) -> bool {
    caller.is_some_and(|caller| match caller {
        ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } | ToolCaller::DaemonOwned { .. } => {
            true
        }
        ToolCaller::Session { .. } | ToolCaller::Agent { .. } => false,
    })
}

impl ToolFamily for AgentTools {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-workflows",
            WORKFLOWS_SERVER_DESCRIPTION,
            vec![
                self.tool(
                    "list_agent_definitions",
                    "List agent definitions. Supports filtering by enabled status, project ID, and usage surface.",
                    "List agent definitions.",
                    list,
                )
                .read_only(true),
                self.tool(
                    "get_agent_definition",
                    "Get full details of an agent definition by name.",
                    "Get full details of an agent definition by name. Requires: name",
                    get,
                )
                .read_only(true),
                self.write(
                    "create_agent_definition",
                    "Create a new agent definition. Validates with AgentDefinitionBody before inserting.",
                    "Create a new agent definition. Requires: name, definition",
                    create,
                ),
                self.write(
                    "toggle_agent_definition",
                    "Enable or disable an agent definition by name.",
                    "Enable or disable an agent definition by name. Requires: name, enabled",
                    toggle,
                ),
                self.write(
                    "delete_agent_definition",
                    "Delete an agent definition by name (soft-delete). Template agents are protected unless force=True.",
                    "Delete an agent definition by name (soft-delete). Requires: name",
                    delete,
                ),
                self.write(
                    "update_agent_rules",
                    "Add or remove rules from an agent definition's workflows.rules list.",
                    "Add or remove rules from an agent definition's workflows. Requires: name",
                    update_rules,
                ),
                self.write(
                    "update_agent_variables",
                    "Set or remove variables from an agent definition's workflows.variables dict.",
                    "Set or remove variables from an agent definition's workflows. Requires: name",
                    update_variables,
                ),
                self.write(
                    "update_agent_step_workflow",
                    "Replace an agent's nested step_workflow. Omitting step_workflow leaves the stored workflow unchanged. Pass clear_step_workflow=true to remove it.",
                    "Replace an agent's nested step_workflow. Requires: name",
                    update_step_workflow,
                ),
            ],
        )
    }
}

fn raised(message: impl Into<String>) -> ToolError {
    ToolError::Failed {
        code: "EXECUTION_ERROR".to_owned(),
        message: message.into(),
    }
}

fn refused(error: String) -> Value {
    json!({"success": false, "error": error})
}

fn not_found(name: &str) -> Value {
    refused(format!("Agent definition '{name}' not found"))
}

impl From<ReadFailed> for ToolError {
    fn from(_: ReadFailed) -> Self {
        raised("Agent definitions could not be read")
    }
}

impl From<WriteFailed> for ToolError {
    fn from(error: WriteFailed) -> Self {
        match error {
            WriteFailed::Conflict(text)
            | WriteFailed::Invalid(text)
            | WriteFailed::Mistyped(text)
            | WriteFailed::NotFound(text) => raised(text),
            WriteFailed::Failed => raised("The agent definition could not be written"),
        }
    }
}

/// `_agent_summary` (`_agents.py:67-88`).
fn summary(row: &StoredRow) -> Value {
    let field = |key: &str| row.body.get(key).cloned().unwrap_or_default();
    let steps = row
        .body
        .get("step_workflow")
        .and_then(|workflow| workflow["steps"].as_array())
        .map_or(0, Vec::len);
    json!({
        "id": row.id,
        "name": row.name,
        "description": row.description,
        "provider": field("provider"),
        "mode": field("mode"),
        "model": field("model"),
        "checkout_mode": field("checkout_mode"),
        "surfaces": row.body.get("surfaces").cloned().unwrap_or_else(|| json!(["spawn"])),
        "has_steps": steps > 0,
        "step_count": steps,
        "enabled": row.enabled,
        "source": row.source,
        "project_id": row.project_id,
    })
}

/// `agent_definition_detail` (`workflows/agent_detail.py:19-34`): the validated body without its
/// endpoint credential, under the row's own columns.
fn detail(row: &StoredRow) -> Result<Value, Vec<ValidationIssue>> {
    let mut raw = row.body.clone();
    raw.entry("name").or_insert_with(|| json!(row.name));
    let mode = raw.get("mode").cloned().unwrap_or_default();
    let body = AgentDefinitionBody::validate(Value::Object(raw), InputMode::IgnoreExtras)?;
    let mut detail = body.normalized().clone();
    if let Some(fields) = detail.as_object_mut() {
        fields.shift_remove("api_token");
    }
    detail["id"] = json!(row.id);
    detail["name"] = json!(row.name);
    if let Some(description) = row.description.as_deref().filter(|text| !text.is_empty()) {
        detail["description"] = json!(description);
    }
    detail["mode"] = mode;
    detail["enabled"] = json!(row.enabled);
    detail["source"] = json!(row.source);
    detail["project_id"] = json!(row.project_id);
    detail["tags"] = json!(row.tags);
    Ok(detail)
}

/// The answer of a write that shows its row. The write has committed, so a stored body that does
/// not validate fails the answer alone, as in Python.
fn shown(row: &StoredRow) -> Result<Value, ToolError> {
    let agent = detail(row).map_err(|issues| raised(validation_text(BODY, &issues)))?;
    Ok(json!({"agent": agent}))
}

async fn list(tools: AgentTools, context: ToolContext, args: ListArgs) -> Result<Value, ToolError> {
    let project_id = args
        .project_id
        .filter(|id| !id.is_empty())
        .or(context.project_id)
        .map(|id| Uuid::parse_str(&id).map_err(|_| raised("project_id is not a UUID")))
        .transpose()?;
    let rows = tools
        .pool
        .transaction(None, async |txn| {
            definition_store::resolved(txn, None, project_id).await
        })
        .await?;
    let surface = args.surface_filter.filter(|surface| !surface.is_empty());
    let agents: Vec<Value> = rows
        .iter()
        .filter(|row| args.enabled.is_none_or(|enabled| row.enabled == enabled))
        .map(summary)
        .filter(|agent| {
            surface.as_ref().is_none_or(|surface| {
                let surfaces = agent["surfaces"].as_array();
                surfaces.is_some_and(|surfaces| surfaces.iter().any(|shown| shown == surface))
            })
        })
        .collect();
    let count = agents.len();
    Ok(json!({"agents": agents, "count": count}))
}

async fn get(tools: AgentTools, context: ToolContext, args: GetArgs) -> Result<Value, ToolError> {
    let Some(row) = tools.find(&context, &args.name).await? else {
        return Ok(not_found(&args.name));
    };
    let mut agent = match detail(&row) {
        Ok(agent) => agent,
        Err(issues) => {
            let text = validation_text(BODY, &issues);
            return Ok(refused(format!("Failed to parse agent definition: {text}")));
        }
    };
    // Only this tool shows an inherited provider by the name it resolves to.
    if matches!(agent["provider"].as_str(), None | Some("inherit")) {
        agent["provider"] = json!("claude");
    }
    Ok(json!({"agent": agent}))
}

async fn create(tools: AgentTools, _: ToolContext, args: CreateArgs) -> Result<Value, ToolError> {
    let CreateArgs {
        name,
        mut definition,
        export,
    } = args;
    definition.insert("name".to_owned(), json!(name));
    let definition = Value::Object(definition);
    let body = match AgentDefinitionBody::validate(definition, InputMode::IgnoreExtras) {
        Ok(body) => body,
        Err(issues) => {
            let text = validation_text(BODY, &issues);
            return Ok(refused(format!("Validation failed: {text}")));
        }
    };
    let taken = || refused(format!("Agent definition '{name}' already exists"));
    // A taken name answers ahead of the write's regex and network checks.
    if definition_store::get_by_name(&tools.pool, &name, None)
        .await?
        .is_some()
    {
        return Ok(taken());
    }
    let row = new_row(&body, None, Some(vec!["user".to_owned()]));
    match definition_store::create_only(&tools.pool, row, tools.extract).await {
        Ok(row) => {
            tools.export(&row, export).await;
            shown(&row)
        }
        Err(WriteFailed::Conflict(_)) => Ok(taken()),
        Err(error) => Err(error.into()),
    }
}

async fn toggle(
    tools: AgentTools,
    context: ToolContext,
    args: ToggleArgs,
) -> Result<Value, ToolError> {
    let Some(row) = tools.find(&context, &args.name).await? else {
        return Ok(not_found(&args.name));
    };
    let edit = Edit {
        enabled: Some(Some(args.enabled)),
        ..Edit::default()
    };
    let (row, ()) = definition_store::edit(&tools.pool, &row.id, None, tools.extract, |_| {
        Ok((edit, ()))
    })
    .await?;
    shown(&row)
}

async fn delete(
    tools: AgentTools,
    context: ToolContext,
    args: DeleteArgs,
) -> Result<Value, ToolError> {
    let name = &args.name;
    let Some(row) = tools.find(&context, name).await? else {
        return Ok(not_found(name));
    };
    if !args.force && row.tags.iter().flatten().any(|tag| tag == BUNDLED_TAG) {
        return Ok(refused(format!(
            "Agent definition '{name}' is bundled and will be re-created on restart. \
             Use force=True to delete anyway."
        )));
    }
    if !definition_store::delete(&tools.pool, &row.id).await? {
        return Ok(refused(format!(
            "Failed to delete agent definition '{name}'"
        )));
    }
    auto_export::remove(&tools.home, &row).await;
    Ok(json!({"deleted": {"id": row.id, "name": row.name}}))
}

async fn update_rules(
    tools: AgentTools,
    context: ToolContext,
    args: RulesArgs,
) -> Result<Value, ToolError> {
    let Some(row) = tools.find(&context, &args.name).await? else {
        return Ok(not_found(&args.name));
    };
    let (row, rules) = edit_body(&tools.pool, &row.id, tools.extract, move |body| {
        edit_rules(body, &args.add, &args.remove)
    })
    .await?;
    tools.export(&row, args.export).await;
    Ok(json!({"rules": rules}))
}

async fn update_variables(
    tools: AgentTools,
    context: ToolContext,
    args: VariablesArgs,
) -> Result<Value, ToolError> {
    let Some(row) = tools.find(&context, &args.name).await? else {
        return Ok(not_found(&args.name));
    };
    let (row, variables) = edit_body(&tools.pool, &row.id, tools.extract, move |body| {
        edit_variables(body, args.set_vars, &args.remove)
    })
    .await?;
    tools.export(&row, args.export).await;
    Ok(json!({"variables": variables}))
}

/// `update_agent_step_workflow` (`__init__.py:600-631`): clearing wins over a program sent with
/// it, and a call that sends neither answers as a read.
async fn update_step_workflow(
    tools: AgentTools,
    context: ToolContext,
    args: StepWorkflowArgs,
) -> Result<Value, ToolError> {
    let StepWorkflowArgs {
        name,
        step_workflow,
        clear_step_workflow,
        export,
    } = args;
    let sent = step_workflow.filter(|_| !clear_step_workflow);
    if sent.is_none() && !clear_step_workflow {
        return get(tools, context, GetArgs { name }).await;
    }
    let Some(row) = tools.find(&context, &name).await? else {
        return Ok(not_found(&name));
    };
    let program = match sent.map(normalized_step_workflow).transpose() {
        Ok(program) => program.unwrap_or_default(),
        Err(issues) => {
            let text = validation_text(STEP_WORKFLOW, &issues);
            return Ok(refused(format!("Validation failed: {text}")));
        }
    };
    let row =
        definition_store::set_step_workflow(&tools.pool, &row.id, tools.extract, &program).await?;
    tools.export(&row, export).await;
    let count = program["steps"].as_array().map_or(0, Vec::len);
    Ok(json!({"step_workflow": program, "step_count": count}))
}
