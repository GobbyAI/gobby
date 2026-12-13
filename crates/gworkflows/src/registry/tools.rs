//! Native rule and workflow tools.

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::RuleServices;
use super::agent_evaluation::{self, EvaluateAgent};
use super::rule_store::{self, BodyFilter};
use super::rules::mutations::{self, Failure};
use super::{validation, views};

/// The rule tools, sharing the routes' services.
pub(crate) struct RuleTools(pub(crate) Arc<RuleServices>);

#[derive(Deserialize, JsonSchema)]
struct ListRules {
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    brief: bool,
}

#[derive(Deserialize, JsonSchema)]
struct GetRule {
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct ToggleRule {
    name: String,
    enabled: bool,
}

/// A failure Python raises: the gateway's raised-exception envelope, with the code its
/// classification gives a database error.
pub(super) fn raised() -> ToolError {
    ToolError::Failed {
        code: "EXECUTION_ERROR".into(),
        message: "Internal server error".into(),
    }
}

impl ToolFamily for RuleTools {
    fn server(&self) -> ToolServer {
        let list = Arc::clone(&self.0);
        let list = ToolDefinition::new(
            "list_rules",
            "List standalone rules. Supports filtering by event, group, and enabled \
             status. Use brief=True for minimal output (name, event, group, enabled only).",
            move |_ctx: ToolContext, request: ListRules| {
                let services = Arc::clone(&list);
                async move { list_rules(&services, request).await }
            },
        )
        .read_only(true);
        let get = Arc::clone(&self.0);
        let get = ToolDefinition::new(
            "get_rule",
            "Get full details of a standalone rule by name.",
            move |ctx: ToolContext, request: GetRule| {
                let services = Arc::clone(&get);
                async move { get_rule(&services, &ctx, request).await }
            },
        )
        .read_only(true);
        let toggle = Arc::clone(&self.0);
        let toggle = ToolDefinition::new(
            "toggle_rule",
            "Enable or disable a standalone rule by name.",
            move |ctx: ToolContext, request: ToggleRule| {
                let services = Arc::clone(&toggle);
                async move { toggle_rule(&services, &ctx, request).await }
            },
        );
        let evaluate = Arc::clone(&self.0);
        let evaluate = ToolDefinition::new(
            "evaluate_agent",
            "Validate an agent definition — tool gates plus inline step workflow, without executing.",
            move |ctx: ToolContext, request: EvaluateAgent| {
                let services = Arc::clone(&evaluate);
                async move { agent_evaluation::evaluate(&services, ctx, request).await }
            },
        )
        .read_only(true);
        ToolServer::new(
            "gobby-workflows",
            "Workflow management - list, activate, status, transition, end",
            vec![evaluate, list, get, toggle],
        )
    }
}

fn caller_project(ctx: &ToolContext) -> Result<Option<&str>, Value> {
    match &ctx.caller {
        Some(ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. }) => {
            Ok(Some(project_id))
        }
        Some(_) => Ok(ctx.project_id.as_deref()),
        None => Err(refused("An authenticated caller is required")),
    }
}

fn refused(message: impl Into<String>) -> Value {
    json!({"success": false, "error": message.into()})
}

async fn get_rule(
    services: &RuleServices,
    ctx: &ToolContext,
    request: GetRule,
) -> Result<Value, ToolError> {
    let project = match caller_project(ctx) {
        Ok(project) => project,
        Err(refusal) => return Ok(refusal),
    };
    let name = request.name;
    let Some(row) = services
        .rule_by_name(&name, project)
        .await
        .map_err(|_| raised())?
    else {
        return Ok(refused(format!("Rule '{name}' not found")));
    };
    let Ok(body) = row.body() else {
        return Ok(refused(format!(
            "Rule '{name}' has an invalid stored definition"
        )));
    };
    let warnings = validation::stored_warnings(&row.name, &body).await;
    Ok(json!({"rule": views::detail(&row, &body, warnings)}))
}

async fn toggle_rule(
    services: &RuleServices,
    ctx: &ToolContext,
    request: ToggleRule,
) -> Result<Value, ToolError> {
    let project = match caller_project(ctx) {
        Ok(project) => project,
        Err(refusal) => return Ok(refusal),
    };
    let (row, warnings) = match mutations::toggle_from_tool(
        services,
        &request.name,
        project,
        request.enabled,
    )
    .await
    {
        Ok(rule) => rule,
        Err(Failure::Store) => return Err(raised()),
        Err(failure) => return Ok(refused(failure.message())),
    };
    let rule = match row.body() {
        Ok(body) => views::detail(&row, &body, warnings),
        Err(_) => json!({"id": row.id, "name": row.name, "enabled": row.enabled}),
    };
    Ok(json!({"rule": rule}))
}

/// `list_rules` with no project: every project's rows, unparseable ones skipped.
async fn list_rules(services: &RuleServices, request: ListRules) -> Result<Value, ToolError> {
    let filter = match (&request.event, &request.group) {
        (Some(event), _) if !event.is_empty() => Some(BodyFilter::Event(event)),
        (_, Some(group)) if !group.is_empty() => Some(BodyFilter::Group(group)),
        _ => None,
    };
    let rows = services
        .pool()
        .transaction(None, async |txn| {
            rule_store::list_live(txn, None, request.enabled, filter).await
        })
        .await
        .map_err(|_| raised())?;
    let rules: Vec<Value> = rows
        .iter()
        .filter_map(|row| {
            let body = row.body().ok()?;
            Some(if request.brief {
                views::brief(row, &body)
            } else {
                views::summary(row, &body, super::template_update(row))
            })
        })
        .collect();
    Ok(json!({"count": rules.len(), "rules": rules}))
}
