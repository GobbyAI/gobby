//! The read-only gcode tool runtime for daemon-owned generation.

use std::path::PathBuf;

use gobby_core::ai::generation::{
    ToolCall, ToolError, ToolExecutor, ToolLoopLimits, ToolPolicy, ToolSchema,
};
use gobby_core::child::ProviderEnvironment;

pub struct ToolRuntime;

impl ToolRuntime {
    pub fn new(
        _policy: ToolPolicy,
        _project: PathBuf,
        _limits: ToolLoopLimits,
        _environment: ProviderEnvironment,
    ) -> Result<Self, ToolError> {
        Ok(Self)
    }
}

impl ToolExecutor for ToolRuntime {
    fn schemas(&self) -> Vec<ToolSchema> {
        Vec::new()
    }

    fn execute(&self, _call: &ToolCall) -> Result<String, ToolError> {
        Err(ToolError {
            message: "read-only tool runtime unavailable".into(),
        })
    }
}
