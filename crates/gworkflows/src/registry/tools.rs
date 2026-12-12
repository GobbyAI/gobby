//! The native read-only rule listing tool.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::RuleServices;
use super::rule_store::{self, BodyFilter};
use super::views;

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

/// A failure Python raises: the gateway's raised-exception envelope, with the code its
/// classification gives a database error.
fn raised() -> ToolError {
    ToolError::Failed {
        code: "EXECUTION_ERROR".into(),
        message: "Internal server error".into(),
    }
}

impl ToolFamily for RuleTools {
    fn server(&self) -> ToolServer {
        let list = Arc::clone(&self.0);
        let tool = ToolDefinition::new(
            "list_rules",
            "List standalone rules. Supports filtering by event, group, and enabled \
             status. Use brief=True for minimal output (name, event, group, enabled only).",
            move |_ctx: ToolContext, request: ListRules| {
                let services = Arc::clone(&list);
                async move { list_rules(&services, request).await }
            },
        )
        .read_only(true);
        ToolServer::new(
            "gobby-workflows",
            "Workflow management - list, activate, status, transition, end",
            vec![tool],
        )
    }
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
