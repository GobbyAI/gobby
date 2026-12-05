use std::sync::Arc;

use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use crate::lifecycle::worker_ops::WorkerOps;

pub(crate) fn family<C>(_pool: Arc<Pool>, _ops: WorkerOps<C>) -> Box<dyn ToolFamily> {
    Box::new(TerminalTools)
}

struct TerminalTools;

impl ToolFamily for TerminalTools {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-sessions",
            "Session management tools",
            [
                "capture_output",
                "send_keys",
                "send_wake",
                "terminate_terminal",
            ]
            .into_iter()
            .map(|name| {
                ToolDefinition::new(name, "Terminal tool", |_, _: Value| async {
                    Ok(json!({"success": false, "error_code": "unimplemented"}))
                })
            })
            .collect(),
        )
    }
}

#[path = "terminal_tools/tests.rs"]
mod tests;
