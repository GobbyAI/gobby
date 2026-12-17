//! Dormant MCP tools for pipeline definitions.

use std::sync::Arc;

use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolServer};
use serde_json::json;

use crate::store::PipelineStore;

/// Definition tools composed into a caller-supplied registry.
pub struct PipelineDefinitionTools;

impl PipelineDefinitionTools {
    pub fn new(_store: Arc<PipelineStore>) -> Self {
        Self
    }
}

impl ToolFamily for PipelineDefinitionTools {
    fn server(&self) -> ToolServer {
        let tools = [
            "list_pipelines",
            "get_pipeline",
            "create_pipeline",
            "update_pipeline",
            "delete_pipeline",
            "export_pipeline",
        ]
        .into_iter()
        .map(|name| {
            ToolDefinition::from_input_schema(
                name,
                "Pipeline definition tool",
                json!({"type": "object"}),
                |_, _| async { Ok(json!({"success": false, "error": "Not implemented"})) },
            )
        })
        .collect();
        ToolServer::new("gobby-workflows", "Workflow definition tools", tools)
    }
}
