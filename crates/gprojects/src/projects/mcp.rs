//! The hub's cross-project inventory tool.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use super::repository::hub_projects;

struct HubProjects {
    pool: Arc<Pool>,
    description: &'static str,
}

/// Contribute the Projects owner to the gateway's existing hub registry.
pub fn hub_tools(pool: Arc<Pool>, description: &'static str) -> impl ToolFamily {
    HubProjects { pool, description }
}

impl ToolFamily for HubProjects {
    fn server(&self) -> ToolServer {
        let pool = Arc::clone(&self.pool);
        let list = ToolDefinition::from_input_schema(
            "list_all_projects",
            "List all initialized gobby projects with names. Use project names with create_task(project='name') for cross-project task creation.",
            json!({
                "type": "object",
                "properties": {"include_system": {"type": "boolean", "default": false}},
                "required": []
            }),
            move |_: ToolContext, arguments: Value| {
                let pool = Arc::clone(&pool);
                let include_system = arguments["include_system"].as_bool().unwrap_or(false);
                // The gateway checks caller admission. This inventory intentionally spans
                // projects, as the Python hub tool does.
                async move { Ok(list_all_projects(&pool, include_system).await) }
            },
        )
        .read_only(true);
        ToolServer::new("gobby-hub", self.description, vec![list])
    }
}

async fn list_all_projects(pool: &Pool, include_system: bool) -> Value {
    const SYSTEM_PREFIXES: [&str; 4] = ["_orphaned", "_migrated", "_personal", "_global"];

    let Ok(rows) = hub_projects(pool).await else {
        return json!({"success": false, "error": "Hub database not available"});
    };
    let projects: Vec<Value> = rows
        .into_iter()
        .filter(|project| {
            include_system
                || !SYSTEM_PREFIXES
                    .iter()
                    .any(|prefix| project.name.starts_with(prefix))
        })
        .map(|project| {
            json!({
                "project_id": project.id,
                "name": project.name,
                "task_count": project.task_count,
                "session_count": project.session_count
            })
        })
        .collect();
    json!({"success": true, "project_count": projects.len(), "projects": projects})
}
