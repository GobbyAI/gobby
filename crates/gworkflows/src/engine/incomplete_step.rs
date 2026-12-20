//! The step workflow an ending session leaves unfinished
//! (`src/gobby/workflows/step_context.py:120-178`).

use gobby_core::postgres_pool::Transaction;
use gobby_sessions::step_instances::stored_step_policy;
use serde_json::{Map, Value as Json};
use uuid::Uuid;

use crate::condition::value::{Value, truthy};
use crate::condition::{Args, Condition, ConditionError, FunctionSet, HelperFuture, Scope};

use super::RuleHelpers;
use super::compiled::rule_functions;
use super::driver::DriverError;
use super::lifecycle::read_error;
use super::pass::{HelperContext, call_helper, has_helper, is_checkout_helper};
use super::step_reads::workflow;
use super::tool_class::ToolClassPolicy;

/// An enabled step workflow whose exit condition does not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncompleteStepWorkflow {
    pub workflow_name: String,
    pub current_step: Option<String>,
    pub exit_condition: Option<String>,
    /// Why the exit condition could not be evaluated.
    pub eval_error: Option<String>,
}

/// `None` when the session has no enabled instance or its instance reached its exit. A stored
/// snapshot that does not validate is `InputUnavailable`: Python reads it as no workflow, which
/// would count the run as complete.
pub async fn incomplete_step(
    txn: &Transaction<'_>,
    session_id: Uuid,
    session_variables: &Map<String, Json>,
    tool_classes: &ToolClassPolicy,
) -> Result<Option<IncompleteStepWorkflow>, DriverError> {
    let Some(stored) = stored_step_policy(txn, session_id)
        .await
        .map_err(read_error)?
    else {
        return Ok(None);
    };
    let workflow = workflow(&stored, session_id)?;
    let mut variables = session_variables.clone();
    variables.extend(workflow.variables);
    if variables.get("step_workflow_complete") == Some(&Json::Bool(true))
        || workflow.steps.is_empty()
    {
        return Ok(None);
    }
    let mut incomplete = IncompleteStepWorkflow {
        workflow_name: stored.agent_name,
        current_step: stored.current_step,
        exit_condition: workflow.exit_condition,
        eval_error: None,
    };
    let Some(source) = incomplete
        .exit_condition
        .as_deref()
        .filter(|source| !source.is_empty())
    else {
        return Ok(Some(incomplete));
    };
    let mut scope = ExitScope {
        current_step: incomplete.current_step.as_deref(),
        variables: &variables,
        no_event: Map::new(),
        tool_classes,
    };
    let exit = match Condition::prepare(source, &FunctionSet::with_builtins(rule_functions)) {
        Ok(condition) => condition.evaluate(&mut scope).await,
        Err(error) => Err(error),
    };
    match exit {
        Ok(value) if truthy(&value) => return Ok(None),
        Ok(_) => {}
        Err(ConditionError::Deterministic(error)) => {
            incomplete.eval_error = Some(error.reason.to_owned());
        }
        Err(ConditionError::Deadline | ConditionError::Cancelled) => {
            return Err(DriverError::DeadlineExceeded);
        }
    }
    Ok(Some(incomplete))
}

/// What an exit condition reads once the session has ended: no event, tool input or checkout.
struct ExitScope<'a> {
    current_step: Option<&'a str>,
    /// The session's variables under the step instance's.
    variables: &'a Map<String, Json>,
    no_event: Map<String, Json>,
    tool_classes: &'a ToolClassPolicy,
}

impl Scope for ExitScope<'_> {
    fn variable(&self, name: &str) -> Option<Value> {
        let json = match name {
            "current_step" => self.current_step.into(),
            "vars" | "variables" => Json::Object(self.variables.clone()),
            _ => return None,
        };
        Value::from_json(&json).ok()
    }

    fn has_function(&self, name: &str) -> bool {
        !is_checkout_helper(name) && has_helper(&RuleHelpers, name)
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        let context = HelperContext {
            variables: self.variables,
            data: &self.no_event,
            metadata: &self.no_event,
            tool_input: None,
            project_path: None,
            facts: None,
        };
        call_helper(&RuleHelpers, self.tool_classes, context, None, name, args)
    }
}
