use serde_json::{Map, Value};

#[derive(Debug, PartialEq, Eq)]
pub struct PendingExecution {
    pub outer_call_id: String,
    pub literal_command: Option<String>,
    pub cell_id: Option<String>,
    pub session_id: Option<String>,
    pub direct: bool,
    pub expects_serialized_result: bool,
    pub workdir: Option<String>,
    pub code_mode_call: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub enum ExecutionState {
    #[default]
    Unrelated,
    Pending,
    Terminal,
    Unknown,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExecutionResolution {
    pub state: ExecutionState,
    pub execution: Option<PendingExecution>,
    pub results: Vec<Map<String, Value>>,
    pub reason: Option<String>,
}
