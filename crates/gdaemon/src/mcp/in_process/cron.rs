use std::sync::Arc;

use gobby_core::domain_error::{DomainError, DomainErrorClass, mcp::error_result};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

pub(crate) struct CronTools(pub Arc<Pool>);

impl ToolFamily for CronTools {
    fn server(&self) -> ToolServer {
        let job = json!({"job_id": {"type": "string"}});
        ToolServer::new(
            "gobby-cron",
            "Cron job management - list, create, update, toggle, delete, run, view history",
            vec![
                self.tool("list_cron_jobs", "List cron jobs with optional filtering by project and enabled state.", json!({
                    "project_id": {"type": "string"},
                    "enabled": {"type": "boolean"},
                    "limit": {"type": "integer", "default": 50, "minimum": 1, "maximum": 200},
                    "cursor": {"type": "string"}
                }), &[]).read_only(true),
                self.tool("create_cron_job", "Create a new cron job. Supports cron expressions, intervals, or one-shot schedules.", json!({
                    "name": {"type": "string"},
                    "action_type": {"type": "string", "enum": ["agent_spawn", "pipeline", "shell"]},
                    "action_config": {"type": "object"},
                    "project_id": {"type": "string", "default": ""},
                    "schedule_type": {"type": "string", "enum": ["cron", "interval", "once"], "default": "cron"},
                    "cron_expr": {"type": "string"},
                    "interval_seconds": {"type": "integer"},
                    "run_at": {"type": "string"},
                    "timezone": {"type": "string"},
                    "description": {"type": "string"}
                }), &["name", "action_type", "action_config"]),
                self.tool("get_cron_job", "Get details for a cron job.", job.clone(), &["job_id"]).read_only(true),
                self.tool("update_cron_job", "Update a cron job's configuration.", json!({
                    "job_id": {"type": "string"},
                    "name": {"type": "string"},
                    "display_name": {"type": "string"},
                    "description": {"type": "string"},
                    "schedule_type": {"type": "string"},
                    "cron_expr": {"type": "string"},
                    "interval_seconds": {"type": "integer"},
                    "timezone": {"type": "string"},
                    "action_type": {"type": "string"},
                    "action_config": {"type": "object"},
                    "enabled": {"type": "boolean"}
                }), &["job_id"]),
                self.tool("toggle_cron_job", "Toggle a cron job's enabled state.", job.clone(), &["job_id"]),
                self.tool("delete_cron_job", "Delete a cron job.", job.clone(), &["job_id"]),
                self.tool("run_cron_job", "Run a cron job immediately.", job, &["job_id"]),
                self.tool("list_cron_runs", "List run history for a cron job.", json!({
                    "job_id": {"type": "string"},
                    "limit": {"type": "integer", "default": 20},
                    "cursor": {"type": "string"}
                }), &["job_id"]).read_only(true),
            ],
        )
    }
}

impl CronTools {
    fn tool(
        &self,
        name: &'static str,
        description: &'static str,
        properties: Value,
        required: &[&str],
    ) -> ToolDefinition {
        let pool = Arc::clone(&self.0);
        let schema = json!({"type": "object", "properties": properties, "required": required});
        ToolDefinition::from_input_schema(name, description, schema, move |context, arguments| {
            let pool = Arc::clone(&pool);
            async move {
                Ok(call(&pool, &context, name, &arguments)
                    .await
                    .unwrap_or_else(|error| error_result(&error)))
            }
        })
    }
}

pub(super) async fn call(
    pool: &Pool,
    context: &ToolContext,
    tool: &str,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let (project, caller) = super::admitted_tool_scope(context).ok_or_else(|| {
        DomainError::new(
            DomainErrorClass::Forbidden,
            "Cron tool requires verified caller scope",
        )
    })?;
    gobby_cron::mcp::call_admitted(
        pool,
        &gobby_cron::family::CRON,
        project,
        caller,
        tool,
        arguments,
    )
    .await
}
