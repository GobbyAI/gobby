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
            vec![ToolDefinition::new(
                "send_wake",
                "Wake a session at its agent prompt",
                |_, _: Value| async {
                    Ok(json!({"success": false, "error_code": "unimplemented"}))
                },
            )],
        )
    }
}

#[path = "terminal_tools/tests.rs"]
mod tests;
