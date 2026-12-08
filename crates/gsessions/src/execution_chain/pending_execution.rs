use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PendingExecution {
    pub outer_call_id: String,
    pub literal_command: Option<String>,
    pub cell_id: Option<String>,
    pub session_id: Option<String>,
    #[serde(default)]
    pub direct: bool,
    #[serde(default)]
    pub expects_serialized_result: bool,
    pub workdir: Option<String>,
    #[serde(default)]
    pub code_mode_call: bool,
}

impl PendingExecution {
    pub(super) fn new(outer_call_id: &str) -> Self {
        Self {
            outer_call_id: outer_call_id.into(),
            literal_command: None,
            cell_id: None,
            session_id: None,
            direct: false,
            expects_serialized_result: false,
            workdir: None,
            code_mode_call: false,
        }
    }

    pub(super) fn type_input(mut self, command: Option<String>) -> Self {
        if command.is_some() && self.literal_command.is_some() {
            self.literal_command = command;
        }
        self
    }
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
