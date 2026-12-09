use std::collections::VecDeque;

use serde_json::Value;

use super::Operation;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Call {
    pub operation: Operation,
    /// A missing argument record imposes no comparison. JSON null is explicit.
    pub args: Option<Value>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ScriptError {
    UnexpectedCall,
    MismatchedCall,
    UnconsumedCalls,
}

pub(crate) struct Script<T> {
    steps: VecDeque<(Call, T)>,
}

impl<T> Script<T> {
    pub fn new(steps: impl IntoIterator<Item = (Call, T)>) -> Self {
        Self {
            steps: steps.into_iter().collect(),
        }
    }

    pub fn call(&mut self, call: &Call) -> Result<T, ScriptError> {
        let (expected, _) = self.steps.front().ok_or(ScriptError::UnexpectedCall)?;
        if expected.operation != call.operation
            || expected
                .args
                .as_ref()
                .is_some_and(|args| call.args.as_ref() != Some(args))
        {
            return Err(ScriptError::MismatchedCall);
        }
        self.steps
            .pop_front()
            .map(|(_, outcome)| outcome)
            .ok_or(ScriptError::UnexpectedCall)
    }

    pub fn finish(self) -> Result<(), ScriptError> {
        if self.steps.is_empty() {
            Ok(())
        } else {
            Err(ScriptError::UnconsumedCalls)
        }
    }
}
