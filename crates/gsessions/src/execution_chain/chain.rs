use serde_json::{Map, Value};

use super::pending_execution::ExecutionResolution;

#[derive(Debug, PartialEq, Eq)]
pub struct CodexNestedExecOutcome {
    pub identity: String,
    pub command: String,
    pub result: Map<String, Value>,
}

#[derive(Default)]
pub struct ExecutionChainCorrelator;

impl ExecutionChainCorrelator {
    pub fn register_call(&mut self, _call_id: &str, _name: &str, _arguments: &Value) -> bool {
        false
    }

    pub fn resolve_output(&mut self, _call_id: &str, _output: &Value) -> ExecutionResolution {
        ExecutionResolution::default()
    }

    pub fn abandon_unresolved_calls(&mut self) {}

    pub fn snapshot_state(&self) -> Value {
        Value::Null
    }
}
