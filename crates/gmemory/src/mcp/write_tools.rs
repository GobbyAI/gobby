//! Memory write and provenance tools, before gateway binding.

use gobby_core::mcp::ToolContext;
use serde_json::{Value, json};

use crate::store::MemoryStore;

#[derive(Clone, Copy)]
pub(crate) enum WriteTool {
    Create,
    Update,
    Delete,
    Restore,
    Promote,
    Demote,
    Move,
}

pub(crate) async fn invoke(
    _store: &MemoryStore,
    _tool: WriteTool,
    _context: &ToolContext,
    _arguments: Value,
) -> Value {
    json!({"success":false,"error":"memory write tools are not available"})
}
