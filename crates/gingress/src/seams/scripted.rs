use serde_json::Value;

use super::Operation;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Call {
    pub operation: Operation,
    pub args: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Outcome {
    Returned(Value),
    Failed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ScriptError {
    UnexpectedCall,
    MismatchedCall,
    UnconsumedCalls,
}

pub(super) struct Script {
    steps: Vec<(Call, Outcome)>,
}

impl Script {
    pub fn new(steps: Vec<(Call, Outcome)>) -> Self {
        Self { steps }
    }

    pub fn call(&mut self, _call: &Call) -> Result<Outcome, ScriptError> {
        Err(ScriptError::UnexpectedCall)
    }

    pub fn finish(self) -> Result<(), ScriptError> {
        if self.steps.is_empty() {
            Ok(())
        } else {
            Err(ScriptError::UnconsumedCalls)
        }
    }
}
