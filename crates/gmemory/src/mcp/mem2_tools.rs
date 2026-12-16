//! Dormant dispatch entry point for the MEM-2 tools.

use gobby_core::{
    family::FamilyContext,
    mcp::{ToolContext, ToolError},
};
use serde_json::Value;

pub struct Mem2Tools {
    _family: FamilyContext,
}

impl Mem2Tools {
    pub fn new(family: FamilyContext) -> Self {
        Self { _family: family }
    }

    pub async fn invoke(
        &self,
        _tool: &str,
        _context: &ToolContext,
        _arguments: Value,
    ) -> Result<Value, ToolError> {
        Err(ToolError::Failed {
            code: "memory_unavailable".into(),
            message: "Memory tools are unavailable".into(),
        })
    }
}
