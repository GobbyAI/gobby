use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

#[derive(Clone, Copy)]
pub(crate) struct CronTools;

impl CronTools {
    pub(crate) const SERVER: &str = "gobby-cron";
}

impl ToolFamily for CronTools {
    fn server(&self) -> ToolServer {
        let job = json!({"job_id": {"type": "string"}});
        let tools = vec![
            tool(
                "list_cron_jobs",
                "List cron jobs.",
                &[],
                json!({
                    "project_id": {"type": ["string", "null"]},
                    "enabled": {"type": ["boolean", "null"]},
                    "limit": {"type": ["integer", "null"], "default": 50, "minimum": 1, "maximum": 200},
                    "cursor": {"type": ["string", "null"]}
                }),
                true,
            ),
            tool(
                "create_cron_job",
                "Create a new cron job.",
                &["name", "action_type", "action_config"],
                json!({
                    "name": {"type": "string"},
                    "action_type": {"enum": ["agent_spawn", "pipeline", "shell"]},
                    "action_config": {"type": "object"},
                    "project_id": {"type": "string", "default": ""},
                    "schedule_type": {"enum": ["cron", "interval", "once"], "default": "cron"},
                    "cron_expr": {"type": ["string", "null"]},
                    "interval_seconds": {"type": ["integer", "null"]},
                    "run_at": {"type": ["string", "null"]},
                    "timezone": {"type": ["string", "null"]},
                    "description": {"type": ["string", "null"]}
                }),
                false,
            ),
            tool(
                "get_cron_job",
                "Get a cron job.",
                &["job_id"],
                job.clone(),
                true,
            ),
            tool(
                "update_cron_job",
                "Update a cron job.",
                &["job_id"],
                json!({
                    "job_id": {"type": "string"},
                    "name": {"type": ["string", "null"]},
                    "display_name": {"type": ["string", "null"]},
                    "description": {"type": ["string", "null"]},
                    "schedule_type": {"type": ["string", "null"]},
                    "cron_expr": {"type": ["string", "null"]},
                    "interval_seconds": {"type": ["integer", "null"]},
                    "timezone": {"type": ["string", "null"]},
                    "action_type": {"type": ["string", "null"]},
                    "action_config": {"type": ["object", "null"]},
                    "enabled": {"type": ["boolean", "null"]}
                }),
                false,
            ),
            tool(
                "toggle_cron_job",
                "Toggle a cron job.",
                &["job_id"],
                job.clone(),
                false,
            ),
            tool(
                "delete_cron_job",
                "Delete a cron job.",
                &["job_id"],
                job.clone(),
                false,
            ),
            tool(
                "run_cron_job",
                "Run a cron job now.",
                &["job_id"],
                job,
                false,
            ),
            tool(
                "list_cron_runs",
                "List cron run history.",
                &["job_id"],
                json!({
                    "job_id": {"type": "string"},
                    "limit": {"type": "integer", "default": 20}
                }),
                true,
            ),
            tool(
                "get_cron_run_output",
                "Read a byte window from the stored output of a cron run.",
                &["run_id"],
                json!({
                    "run_id": {"type": "string"},
                    "offset": {"type": "integer", "minimum": 0},
                    "length": {"type": "integer", "minimum": 1}
                }),
                true,
            ),
        ];
        ToolServer::new(
            Self::SERVER,
            "Cron job management - list, create, update, toggle, delete, run, view history",
            tools,
        )
    }
}

fn tool(
    name: &'static str,
    description: &'static str,
    required: &[&str],
    properties: Value,
    read_only: bool,
) -> ToolDefinition {
    ToolDefinition::from_input_schema(
        name,
        description,
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        }),
        move |context: ToolContext, arguments: Value| async move {
            call(gobby_cron::family::CRON.pool(), &context, name, &arguments)
                .await
                .map_err(domain_error)
        },
    )
    .read_only(read_only)
}

pub(super) async fn call(
    pool: Option<&Pool>,
    context: &ToolContext,
    name: &str,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let (project, caller) = super::admitted_tool_scope(context).ok_or_else(|| {
        DomainError::new(
            DomainErrorClass::Forbidden,
            "Cron tools require an admitted project and caller",
        )
    })?;
    let pool = pool.ok_or_else(|| {
        DomainError::new(
            DomainErrorClass::Unavailable,
            "Cron service is not available",
        )
    })?;
    gobby_cron::mcp::call_admitted(
        pool,
        &gobby_cron::family::CRON,
        project,
        caller,
        name,
        arguments,
    )
    .await
}

fn domain_error(error: DomainError) -> ToolError {
    let code = error
        .detail()
        .and_then(|detail| detail.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| error.class().as_str());
    ToolError::Failed {
        code: code.into(),
        message: error.message().into(),
    }
}
