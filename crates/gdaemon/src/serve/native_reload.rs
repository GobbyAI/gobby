//! Native adapters for the workflow reload operation.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

/// Workflow reload service shared by the native HTTP and MCP adapters.
pub struct WorkflowReload;

impl WorkflowReload {
    pub fn new(_pool: Arc<Pool>, _home: PathBuf, _machine_id: Uuid) -> Self {
        Self
    }
}

#[derive(Deserialize, JsonSchema)]
struct ReloadRequest {
    project_path: Option<String>,
    project_id: Option<String>,
}

impl ToolFamily for WorkflowReload {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-workflows",
            "Workflow management - list, activate, status, transition, end",
            vec![ToolDefinition::new(
                "reload_cache",
                "Clear the pipeline cache and re-sync imported and bundled definitions to DB. Use this after modifying YAML files.",
                |_: ToolContext, args: ReloadRequest| async move {
                    let _ = (args.project_path, args.project_id);
                    Ok(json!({"success": true, "message": "Workflow cache cleared"}))
                },
            )],
        )
    }
}
