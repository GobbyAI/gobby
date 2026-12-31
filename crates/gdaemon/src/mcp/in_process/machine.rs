//! `gobby-hub:get_machine_id`, served by the daemon from its own home.

use std::path::PathBuf;

use gobby_core::machine::{MachineIdError, read_machine_id_from_home};
use gobby_core::mcp::{ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_tasks::mcp::HUB_DESCRIPTION;
use serde_json::{Value, json};

/// The tool over the daemon's resolved Gobby home.
pub struct MachineIdTool(pub PathBuf);

impl ToolFamily for MachineIdTool {
    fn server(&self) -> ToolServer {
        let home = self.0.clone();
        let tool = ToolDefinition::from_input_schema(
            "get_machine_id",
            "Get the daemon's machine identifier. Use this from sandboxed agents that cannot read ~/.gobby/machine_id directly.",
            json!({"type": "object", "properties": {}, "required": []}),
            move |_, _| std::future::ready(answer(read_machine_id_from_home(&home))),
        )
        .read_only(true);
        ToolServer::new("gobby-hub", HUB_DESCRIPTION, vec![tool])
    }
}

/// Python would create an absent file; the daemon never starts without one, so its absence is
/// Python's not-found answer.
fn answer(read: Result<String, MachineIdError>) -> Result<Value, ToolError> {
    match read {
        Ok(id) => Ok(json!({"success": true, "machine_id": id})),
        Err(MachineIdError::Missing | MachineIdError::Empty) => Ok(json!({
            "success": false,
            "error": "machine_id not found - daemon may not have initialized properly",
        })),
        Err(error) => Err(ToolError::Failed {
            code: "EXECUTION_ERROR".into(),
            message: format!("Failed to retrieve or create machine ID: {error}"),
        }),
    }
}
