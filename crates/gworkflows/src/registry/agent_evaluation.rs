//! Read-only linting of an effective agent definition and its inline steps.

mod diagnostics;
mod trace;

use gobby_core::mcp::{ToolContext, ToolError};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_templates::{
    Definition, DefinitionReadError,
    agent_model::{AgentDefinitionBody, InputMode, builtin_default},
    read_effective_agent_definition, resolve_definition,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{AgentMcpInventoryReader, RuleServices};

#[derive(Deserialize, JsonSchema)]
pub(super) struct EvaluateAgent {
    name: String,
}

#[derive(Serialize)]
struct Finding {
    layer: &'static str,
    level: &'static str,
    code: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<Value>,
}

#[derive(Serialize)]
struct Evaluation {
    valid: bool,
    items: Vec<Finding>,
    workflow_name: String,
    step_trace: Vec<Value>,
    lifecycle_path: Vec<String>,
    variables_declared: Vec<String>,
}

impl Evaluation {
    fn new(workflow_name: String) -> Self {
        Self {
            valid: true,
            items: Vec::new(),
            workflow_name,
            step_trace: Vec::new(),
            lifecycle_path: Vec::new(),
            variables_declared: Vec::new(),
        }
    }

    fn finding(
        &mut self,
        layer: &'static str,
        level: &'static str,
        code: &'static str,
        message: String,
        detail: Value,
    ) {
        self.valid &= level != "error";
        self.items.push(Finding {
            layer,
            level,
            code,
            message,
            detail: (!detail.is_null()).then_some(detail),
        });
    }
}

pub(super) async fn evaluate(
    services: &RuleServices,
    context: ToolContext,
    request: EvaluateAgent,
) -> Result<Value, ToolError> {
    let Some(project) = context
        .project_id
        .as_deref()
        .filter(|_| context.caller.is_some())
    else {
        return Err(ToolError::Failed {
            code: "PERMISSION_DENIED".into(),
            message: "Agent evaluation requires a verified caller and project".into(),
        });
    };
    let name = request.name;
    let stored = read_effective_agent_definition(services.pool(), &name, project)
        .await
        .map_err(|_| super::tools::raised())?;
    let agent = stored
        .and_then(|mut stored| {
            stored
                .body
                .entry("name")
                .or_insert_with(|| stored.identity.name.into());
            AgentDefinitionBody::validate(Value::Object(stored.body), InputMode::IgnoreExtras).ok()
        })
        .or_else(|| {
            (name == "default")
                .then(builtin_default)
                .and_then(|body| AgentDefinitionBody::validate(body, InputMode::IgnoreExtras).ok())
        });
    let inventory = services
        .agent_mcp_inventory()
        .map(|reader| (reader, project));
    evaluate_definition(name, agent, inventory).await
}

/// Evaluates an installed definition for the admitted operator's CLI without MCP inventory.
pub async fn evaluate_installed_agent(
    pool: &Pool,
    name: &str,
    project: Option<Uuid>,
) -> Result<Value, ToolError> {
    let stored = pool
        .read_snapshot(async |tx| {
            Ok::<_, TransactionError>(resolve_definition(tx, name, project).await)
        })
        .await
        .map_err(|_| super::tools::raised())?;
    let agent = match stored {
        Ok(Definition::Found(stored)) => Some(stored.body),
        Ok(Definition::Missing | Definition::Invalid) if name == "default" => Some(
            AgentDefinitionBody::validate(builtin_default(), InputMode::IgnoreExtras)
                .map_err(|_| super::tools::raised())?,
        ),
        Ok(Definition::Missing) => None,
        Ok(Definition::Invalid) | Err(DefinitionReadError::RetiredTerminalBackend) => {
            let mut result = Evaluation::new(name.to_owned());
            result.finding(
                "structure",
                "error",
                "INVALID_AGENT_DEFINITION",
                format!("Agent '{name}' has an invalid definition"),
                Value::Null,
            );
            return serde_json::to_value(result).map_err(|_| super::tools::raised());
        }
        Err(DefinitionReadError::Failed) => return Err(super::tools::raised()),
    };
    evaluate_definition(name.to_owned(), agent, None).await
}

async fn evaluate_definition(
    name: String,
    agent: Option<AgentDefinitionBody>,
    inventory: Option<(&dyn AgentMcpInventoryReader, &str)>,
) -> Result<Value, ToolError> {
    let mut result = Evaluation::new(name.clone());
    let Some(agent) = agent else {
        result.finding(
            "structure",
            "error",
            "AGENT_NOT_FOUND",
            format!("Agent '{name}' not found"),
            Value::Null,
        );
        return serde_json::to_value(result).map_err(|_| super::tools::raised());
    };
    let agent = agent.normalized();
    let name = field(agent, "name", &name);
    result.workflow_name = name.to_owned();
    let owner = format!("Agent '{name}'");
    let inline = agent.get("step_workflow").filter(|value| value.is_object());
    let steps = inline.map_or(&[][..], |workflow| array(&workflow["steps"]));
    diagnostics::gates(&mut result, &owner, agent, false);
    for step in steps {
        diagnostics::gates(
            &mut result,
            &format!("Step '{}'", step_name(step)),
            step,
            true,
        );
    }

    if let Some(workflow) = inline {
        result.variables_declared = workflow["variables"]
            .as_object()
            .into_iter()
            .flat_map(|vars| vars.keys().cloned())
            .collect();
        trace::build(&mut result, steps);
        diagnostics::structure(&mut result, workflow, steps);
    } else {
        result.finding(
            "structure",
            "info",
            "NO_STEP_WORKFLOW",
            format!("Agent '{name}' has no step workflow"),
            Value::Null,
        );
    }

    match inventory {
        Some((reader, project)) => match reader.read(project).await {
            Ok(inventory) => diagnostics::inventory(&mut result, &owner, agent, steps, &inventory),
            Err(_) => result.finding(
                "semantics",
                "warning",
                "MCP_QUERY_FAILED",
                "Failed to query MCP servers".into(),
                Value::Null,
            ),
        },
        None if inline.is_some() => result.finding(
            "semantics",
            "info",
            "SEMANTIC_CHECKS_SKIPPED",
            "Semantic checks skipped (no MCP connection)".into(),
            Value::Null,
        ),
        None => {}
    }
    serde_json::to_value(result).map_err(|_| super::tools::raised())
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn field<'a>(value: &'a Value, key: &str, fallback: &'a str) -> &'a str {
    value[key].as_str().unwrap_or(fallback)
}

fn step_name(step: &Value) -> &str {
    field(step, "name", "")
}
