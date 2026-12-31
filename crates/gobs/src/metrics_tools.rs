//! The dormant native metrics MCP family.

mod events;
mod rows;

use std::sync::{Arc, OnceLock};

use chrono::Utc;
use gobby_ai::providers::usage::{CapacitySnapshot, UsageService};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::maintenance::{IterationError, cleanup_project_tool_metrics};
use crate::usage_ledger::{self, LedgerError};

const SERVER: &str = "gobby-metrics";
const UNAVAILABLE: &str = "Failed to read metrics";

/// Build the metrics descriptors and their native handlers.
pub fn family(pool: Arc<Pool>, capacity: Option<Arc<UsageService>>) -> Box<dyn ToolFamily> {
    family_with_capacity_slot(
        pool,
        Arc::new(capacity.map(OnceLock::from).unwrap_or_default()),
    )
}

/// Build handlers that can see the usage service installed during daemon startup.
pub fn family_with_capacity_slot(
    pool: Arc<Pool>,
    capacity: Arc<OnceLock<Arc<UsageService>>>,
) -> Box<dyn ToolFamily> {
    Box::new(MetricsTools { pool, capacity })
}

#[derive(Clone)]
struct MetricsTools {
    pool: Arc<Pool>,
    capacity: Arc<OnceLock<Arc<UsageService>>>,
}

impl ToolFamily for MetricsTools {
    fn server(&self) -> ToolServer {
        let string = json!({"type": "string"});
        let filters = json!({"server_name": string, "tool_name": string});
        let named = json!({"server_name": string, "tool_name": string, "project_id": string});
        let window = json!({"hours": {"type": "integer", "default": 24}, "session_id": string});
        let mut tools = Vec::new();
        let mut add = |name, description, properties, required: &[&str]| {
            let owner = self.clone();
            let mut schema = json!({
                "type": "object", "properties": properties, "required": required,
                "additionalProperties": false,
            });
            if name == "get_tool_success_rate" {
                // Python describes project_id as required but permits omission at invocation.
                let mut invocation = schema.clone();
                invocation["required"] = json!(["server_name", "tool_name"]);
                schema["definitions"] = json!({"invocation": invocation});
                schema["$ref"] = json!("#/definitions/invocation");
            }
            tools.push(
                ToolDefinition::from_input_schema(
                    name,
                    description,
                    schema,
                    move |ctx, arguments| {
                        let owner = owner.clone();
                        async move { owner.call(name, &ctx, &arguments).await }
                    },
                )
                .read_only(is_read_only(name)),
            );
        };
        add(
            "get_tool_metrics",
            "Get metrics for MCP tools including call count, success rate, and latency.",
            named.clone(),
            &[],
        );
        add(
            "get_provider_capacity",
            "Get normalized provider usage capacity without starting an agent turn.",
            json!({"provider": string}),
            &["provider"],
        );
        add(
            "get_top_tools",
            "Get top tools by usage, success rate, or latency.",
            json!({"project_id": string, "limit": {"type": "integer", "default": 10},
                "order_by": {"type": "string", "default": "call_count"}}),
            &[],
        );
        add(
            "get_failing_tools",
            "Get tools with high failure rates above a threshold.",
            json!({"project_id": string, "threshold": {"type": "number", "default": 0.5},
                "limit": {"type": "integer", "default": 10}}),
            &[],
        );
        add(
            "get_tool_success_rate",
            "Get success rate for a specific tool.",
            named,
            &["server_name", "tool_name", "project_id"],
        );
        add(
            "reset_metrics",
            "Reset metrics in the calling project, optionally filtered by server/tool.",
            filters.clone(),
            &[],
        );
        add(
            "reset_tool_metrics",
            "Reset metrics for a specific tool in the calling project.",
            filters,
            &[],
        );
        add(
            "cleanup_old_metrics",
            "Delete metrics older than retention period (default 7 days).",
            json!({"retention_days": {"type": "integer", "default": 7}}),
            &[],
        );
        add(
            "get_retention_stats",
            "Get statistics about metrics retention and age.",
            json!({}),
            &[],
        );
        add(
            "get_usage_report",
            "Get token usage report for a specified time period.",
            json!({"days": {"type": "integer", "default": 1}}),
            &[],
        );
        add(
            "get_usage_ledger",
            concat!(
                "Usage ledger page for one session or one task: token rows, totals, reported spend, ",
                "and per-source coverage. Pass exactly one of session_id or task_id."
            ),
            json!({"session_id": string, "task_id": string, "cursor": string,
            "limit": {"type": "integer", "default": 200}}),
            &[],
        );
        add(
            "get_session_tools",
            "Get per-tool call breakdown for a specific session.",
            json!({"session_id": string}),
            &["session_id"],
        );
        add(
            "get_rule_metrics",
            "Get historical rule block counts and block latency.",
            window.clone(),
            &[],
        );
        add(
            "get_skill_metrics",
            "Get skill search and invocation stats.",
            window,
            &[],
        );
        add(
            "get_metrics_timeseries",
            "Get time-bucketed metrics for dashboard charts. Supports \
             1h/6h/12h/24h/7d/30d/all ranges.",
            json!({"event_type": {"type": "string", "default": "tool_call"},
            "time_range": {"type": "string", "default": "24h"}, "name": string,
            "session_id": string}),
            &[],
        );
        ToolServer::new(
            SERVER,
            "Tool metrics - query call counts, success rates, latency",
            tools,
        )
    }
}

impl MetricsTools {
    async fn call(
        &self,
        name: &str,
        context: &ToolContext,
        args: &Value,
    ) -> Result<Value, ToolError> {
        let caller_project = caller_project(context.caller.as_ref(), is_read_only(name))?;
        let server = text(args, "server_name");
        let tool = text(args, "tool_name");
        match name {
            "cleanup_old_metrics" => {
                let days = integer(args, "retention_days", 7)?;
                if days < 1 {
                    return Err(failed("retention_days must be at least 1"));
                }
                let project = require_project(caller_project, "clean up metrics")?;
                let days =
                    i32::try_from(days).map_err(|_| failed("retention_days is too large"))?;
                let deleted = cleanup_project_tool_metrics(&self.pool, Utc::now(), days, project)
                    .await
                    .map_err(|error| match error {
                        IterationError::Database(error) => {
                            write_error(error, "Failed to clean up metrics")
                        }
                        _ => failed("retention_days is too large"),
                    })?;
                return Ok(json!({"deleted_count": deleted, "retention_days": days}));
            }
            "reset_metrics" | "reset_tool_metrics" => {
                let project = require_project(caller_project, "reset metrics")?;
                if name == "reset_metrics" && server.is_none() && tool.is_none() {
                    return Err(failed("reset_metrics requires at least one filter"));
                }
                let deleted = rows::reset(&self.pool, project, server, tool)
                    .await
                    .map_err(|error| write_error(error, "Failed to reset metrics"))?;
                return Ok(if name == "reset_metrics" {
                    json!({"deleted_count": deleted})
                } else {
                    json!({"deleted_count": deleted, "server_name": args["server_name"], "tool_name": args["tool_name"]})
                });
            }
            "get_provider_capacity" => {
                return self
                    .provider_capacity(args["provider"].as_str().unwrap_or_default())
                    .await;
            }
            _ => {}
        }
        if name == "get_usage_ledger" {
            let project = require_project(caller_project, "read the usage ledger")?;
            let client = self.pool.get().await.map_err(|_| failed(UNAVAILABLE))?;
            return usage_ledger::page(
                &client,
                Some(project),
                args["session_id"].as_str(),
                args["task_id"].as_str(),
                args["cursor"].as_str(),
                integer(args, "limit", 200)?,
            )
            .await
            .map_err(|error| match error {
                LedgerError::Invalid(message) => failed(message),
                LedgerError::Forbidden(message) => failed(message),
                LedgerError::Query(_) => failed("Failed to read the usage ledger"),
            });
        }
        let requested = text(args, "project_id");
        if name == "get_tool_success_rate" && requested.is_none() {
            return Ok(json!({
                "server_name": args["server_name"], "tool_name": args["tool_name"], "success_rate": null,
            }));
        }
        let project = read_project(caller_project, requested)?;
        let client = self.pool.get().await.map_err(|_| failed(UNAVAILABLE))?;
        let result = match name {
            "get_tool_metrics" => rows::metrics(&client, project, server, tool).await,
            "get_top_tools" => {
                rows::top(
                    &client,
                    project,
                    integer(args, "limit", 10)?,
                    text(args, "order_by"),
                )
                .await
            }
            "get_failing_tools" => {
                rows::failing(
                    &client,
                    project,
                    integer(args, "limit", 10)?,
                    args["threshold"].as_f64().unwrap_or(0.5),
                )
                .await
            }
            "get_tool_success_rate" => {
                rows::success_rate(
                    &client,
                    project,
                    args["server_name"].as_str().unwrap_or_default(),
                    args["tool_name"].as_str().unwrap_or_default(),
                )
                .await
            }
            "get_retention_stats" => rows::retention(&client, project).await,
            "get_usage_report" => events::usage(&client, project, integer(args, "days", 1)?).await,
            "get_session_tools" => {
                events::session_tools(
                    &client,
                    project,
                    args["session_id"].as_str().unwrap_or_default(),
                )
                .await
            }
            "get_rule_metrics" | "get_skill_metrics" => {
                events::grouped(
                    &client,
                    project,
                    text(args, "session_id"),
                    integer(args, "hours", 24)?,
                    name == "get_rule_metrics",
                )
                .await
            }
            "get_metrics_timeseries" => events::timeseries(&client, project, args).await,
            _ => unreachable!("metric tool names come from the descriptors"),
        };
        result.map_err(|_| failed(UNAVAILABLE))
    }

    async fn provider_capacity(&self, provider: &str) -> Result<Value, ToolError> {
        let snapshot = match self.capacity.get() {
            Some(service) => service
                .get(provider)
                .await
                .map_err(|_| failed("Failed to read provider capacity"))?,
            None => {
                CapacitySnapshot::unknown(provider, &format!("no {provider} quota observation"))
            }
        };
        Ok(snapshot.to_json())
    }
}

fn is_read_only(name: &str) -> bool {
    !matches!(
        name,
        "reset_metrics" | "reset_tool_metrics" | "cleanup_old_metrics"
    )
}

fn caller_project(caller: Option<&ToolCaller>, read_only: bool) -> Result<Option<Uuid>, ToolError> {
    match caller {
        Some(ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. }) => {
            Uuid::parse_str(project_id)
                .map(Some)
                .map_err(|_| failed("Invalid calling project"))
        }
        Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }) => Ok(None),
        Some(ToolCaller::DaemonOwned { .. }) | None if read_only => {
            Err(failed("A verified caller is required to read metrics"))
        }
        Some(ToolCaller::DaemonOwned { .. }) | None => Ok(None),
    }
}

fn require_project(project: Option<Uuid>, action: &str) -> Result<Uuid, ToolError> {
    project.ok_or_else(|| failed(format!("A project context is required to {action}")))
}

fn read_project(project: Option<Uuid>, requested: Option<&str>) -> Result<Option<Uuid>, ToolError> {
    let requested = requested
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| failed("project_id must be a UUID"))?;
    match (project, requested) {
        (Some(own), Some(requested)) if own != requested => {
            Err(failed("Project is outside the calling project"))
        }
        (own, requested) => Ok(own.or(requested)),
    }
}

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args[key].as_str().filter(|text| !text.is_empty())
}

fn integer(args: &Value, key: &str, default: i64) -> Result<i64, ToolError> {
    args.get(key).map_or(Ok(default), |value| {
        value.as_i64().ok_or_else(|| {
            ToolError::InvalidArguments(format!("{key} must fit in a signed 64-bit integer"))
        })
    })
}

fn failed(message: impl Into<String>) -> ToolError {
    ToolError::Failed {
        code: "tool_error".to_owned(),
        message: message.into(),
    }
}

fn write_error(error: TransactionError, message: &'static str) -> ToolError {
    match error {
        TransactionError::Stale(stale) => ToolError::Failed {
            code: "stale_authority".to_owned(),
            message: stale.to_string(),
        },
        _ => failed(message),
    }
}
