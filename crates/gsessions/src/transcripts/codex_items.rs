use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub struct CommandExecutionOutcome {
    pub command: String,
    pub exit_code: Option<i64>,
    pub success: Option<bool>,
    pub output: String,
    pub cwd: Option<String>,
}

pub fn normalize_command_execution(_item: &Value) -> Option<CommandExecutionOutcome> {
    None
}
