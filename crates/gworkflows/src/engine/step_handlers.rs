//! A step's `on_mcp_before` handlers (`src/gobby/workflows/engine/enforcement_handlers.py:76-198`).

use serde_json::{Map, Value as Json};

use crate::condition::value::{Value, truthy as holds};
use crate::condition::{
    Args, Condition, ConditionError, FunctionSet, HelperError, HelperFuture, Scope, Vocabulary,
};

use super::agent_tools::{is_reserved, python_text};
use super::compiled::rule_functions;
use super::driver::{DriverError, PassProject};
use super::lifecycle::{EnforcementInput, truthy};
use super::pass::{
    CheckoutHelpers, HelperContext, HelperHost, SKILL_LOADED, call_helper, has_helper,
    is_checkout_helper,
};
use super::step_tools::ActiveStep;

/// Text that marks a handler's value as an expression.
const EXPRESSION_MARKERS: [&str; 14] = [
    "vars.",
    "variables.",
    "tool_input.",
    "tool_output.",
    " + ",
    " - ",
    " and ",
    " or ",
    " not ",
    ".get(",
    "len(",
    "int(",
    "str(",
    "bool(",
];

/// The functions a handler's value may call (`src/gobby/workflows/safe_evaluator.py:428-448`).
fn value_functions(name: &str) -> bool {
    matches!(
        name,
        "len"
            | "bool"
            | "str"
            | "int"
            | "list"
            | "dict"
            | "any"
            | "all"
            | "isinstance"
            | SKILL_LOADED
    )
}

/// What the handlers of one call did.
pub(super) struct HandlerRun {
    /// Writes in order. They stand on a refusal too.
    pub writes: Vec<(String, Json)>,
    /// The reason of the handler that refused the call.
    pub refusal: Option<String>,
}

/// Run the handlers in order over the inner call's `arguments`. A refusal ends the run.
pub(super) async fn run(
    handlers: &[&Map<String, Json>],
    host: &dyn HelperHost,
    checkout: Option<&mut dyn CheckoutHelpers>,
    input: EnforcementInput<'_>,
    step: &ActiveStep,
    mcp_key: &str,
    arguments: Map<String, Json>,
) -> Result<HandlerRun, DriverError> {
    let mut variables = input.variables.clone();
    variables.extend(step.variables.clone());
    let mut scope = HandlerScope {
        host,
        checkout,
        input,
        variables,
        arguments,
        output: None,
        phase: Phase::Handler,
        no_event: Map::new(),
        calls_helpers: false,
    };
    let mut writes = Vec::new();
    for handler in handlers {
        let given = |key: &str| handler.get(key).filter(|value| truthy(Some(value)));
        // An action that is not text names none that Python knows.
        let action =
            given("action").map_or("set_variable", |action| action.as_str().unwrap_or_default());
        if let Some(when) = given("when")
            && !scope.condition(when, action == "block").await?
        {
            continue;
        }
        match action {
            "set_variable" => {
                let Some(value) = scope.value(handler.get("value")).await? else {
                    continue;
                };
                let name = match handler.get("variable") {
                    None | Some(Json::Null) => continue,
                    Some(Json::String(name)) => name,
                    Some(_) => return Err(DriverError::InputUnavailable),
                };
                if is_reserved(name) {
                    continue;
                }
                scope.variables.insert(name.clone(), value.clone());
                writes.push((name.clone(), value));
            }
            "block" => {
                let reason = match given("reason") {
                    Some(reason) => python_text(Some(reason), "")?,
                    None => format!(
                        "MCP tool '{mcp_key}' is blocked by a workflow on_mcp_before handler."
                    ),
                };
                return Ok(HandlerRun {
                    writes,
                    refusal: Some(reason),
                });
            }
            _ => {}
        }
    }
    Ok(HandlerRun {
        writes,
        refusal: None,
    })
}

enum Phase<'a> {
    Handler,
    Transition,
    Exit(&'a str),
}

/// What a handler's expressions read: no event and no variable by its bare name.
pub(super) struct HandlerScope<'a, 'c> {
    host: &'a dyn HelperHost,
    /// The only answer to a checkout helper. The host would read the first argument's directories.
    checkout: Option<&'c mut (dyn CheckoutHelpers + 'c)>,
    input: EnforcementInput<'a>,
    /// The session's variables under the step instance's, with the writes so far.
    variables: Map<String, Json>,
    arguments: Map<String, Json>,
    output: Option<&'a Json>,
    phase: Phase<'a>,
    no_event: Map<String, Json>,
    /// A `when` calls the rule helpers; a value calls `skill_loaded` alone.
    calls_helpers: bool,
}

impl<'a, 'c> HandlerScope<'a, 'c> {
    pub(super) fn completion(
        host: &'a dyn HelperHost,
        checkout: Option<&'c mut dyn CheckoutHelpers>,
        input: EnforcementInput<'a>,
        workflow_variables: &Map<String, Json>,
        arguments: Map<String, Json>,
        output: Option<&'a Json>,
    ) -> Self {
        let mut variables = input.variables.clone();
        variables.extend(workflow_variables.clone());
        Self {
            host,
            checkout,
            input,
            variables,
            arguments,
            output: Some(output.unwrap_or(&Json::Null)),
            phase: Phase::Handler,
            no_event: Map::new(),
            calls_helpers: false,
        }
    }

    pub(super) fn set(&mut self, name: String, value: Json) {
        self.variables.insert(name, value);
    }

    pub(super) async fn workflow_condition(
        &mut self,
        source: &str,
        exit_step: Option<&'a str>,
    ) -> Result<bool, DriverError> {
        self.phase = exit_step.map_or(Phase::Transition, Phase::Exit);
        let result = self.condition_text(source, false).await;
        self.phase = Phase::Handler;
        result
    }

    pub(super) fn successful_variable(&self) -> Option<(String, Json)> {
        let name = self
            .arguments
            .get("name")
            .filter(|name| truthy(Some(name)))
            .or_else(|| self.arguments.get("variable"))?
            .as_str()
            .filter(|name| !name.is_empty())?;
        let value = self
            .output
            .and_then(|result| {
                result
                    .get("value")
                    .or_else(|| result.get("result")?.get("value"))
            })
            .or_else(|| self.arguments.get("value"))
            .cloned()
            .unwrap_or_default();
        Some((name.to_owned(), value))
    }

    /// Whether a `when` holds. One that cannot be evaluated holds for a block only
    /// (`templating.py:359-395`).
    pub(super) async fn condition(
        &mut self,
        when: &Json,
        block: bool,
    ) -> Result<bool, DriverError> {
        let Some(source) = when.as_str() else {
            return Ok(block);
        };
        self.condition_text(source, block).await
    }

    async fn condition_text(&mut self, source: &str, block: bool) -> Result<bool, DriverError> {
        self.calls_helpers = true;
        let functions = FunctionSet::with_builtins(rule_functions);
        let value = self.evaluate(source, &functions).await?;
        Ok(value.map_or(block, |value| holds(&value)))
    }

    /// The value to store, or `None` when its expression cannot be evaluated.
    pub(super) async fn value(
        &mut self,
        value: Option<&Json>,
    ) -> Result<Option<Json>, DriverError> {
        let source = match value {
            Some(Json::String(text))
                if EXPRESSION_MARKERS.iter().any(|mark| text.contains(mark)) =>
            {
                text
            }
            literal => return Ok(Some(literal.cloned().unwrap_or_default())),
        };
        self.calls_helpers = false;
        let functions = FunctionSet::exact(value_functions);
        let value = self.evaluate(source, &functions).await?;
        Ok(value.map(|value| value.to_json()))
    }

    async fn evaluate(
        &mut self,
        source: &str,
        functions: &impl Vocabulary,
    ) -> Result<Option<Value>, DriverError> {
        let Ok(condition) = Condition::prepare(source, functions) else {
            return Ok(None);
        };
        match condition.evaluate(self).await {
            Ok(value) => Ok(Some(value)),
            Err(ConditionError::Deadline | ConditionError::Cancelled) => {
                Err(DriverError::DeadlineExceeded)
            }
            Err(ConditionError::Deterministic(_)) => Ok(None),
        }
    }
}

impl Scope for HandlerScope<'_, '_> {
    fn variable(&self, name: &str) -> Option<Value> {
        match self.phase {
            Phase::Transition if name != "vars" => return None,
            Phase::Exit(step) if name == "current_step" => {
                return Value::from_json(&step.into()).ok();
            }
            Phase::Exit(_) if !matches!(name, "vars" | "variables") => return None,
            _ => {}
        }
        let json = match name {
            "session_id" => self
                .input
                .session_id
                .map_or(Json::Null, |id| id.to_string().into()),
            "vars" | "variables" => Json::Object(self.variables.clone()),
            "tool_input" => Json::Object(self.arguments.clone()),
            "tool_output" => return self.output.and_then(|output| Value::from_json(output).ok()),
            _ => return None,
        };
        Value::from_json(&json).ok()
    }

    fn has_function(&self, name: &str) -> bool {
        if is_checkout_helper(name) {
            return self.calls_helpers && self.checkout.is_some();
        }
        name == SKILL_LOADED || self.calls_helpers && has_helper(self.host, name)
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        if is_checkout_helper(name) {
            let project = match self.input.project {
                PassProject::Project(id) => Some(id),
                PassProject::GlobalOnly => None,
            };
            let result = match &mut self.checkout {
                Some(checkout) => checkout.call(project, None, &self.variables, name, args),
                None => Err(HelperError::UnavailableReader),
            };
            return Box::pin(async move { result });
        }
        let context = HelperContext {
            variables: &self.variables,
            data: &self.no_event,
            metadata: &self.no_event,
            tool_input: Some(&self.arguments),
            project_path: None,
            facts: None,
        };
        call_helper(
            self.host,
            self.input.tool_classes,
            context,
            None,
            name,
            args,
        )
    }
}
