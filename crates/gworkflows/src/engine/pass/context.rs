//! The names a rule condition or template reads, split from the pass.

use serde_json::{Map, Value as Json, json};

use super::super::eval_context::{TASK_VARIABLE_DEFAULTS, is_fact_name};
use super::PassInput;
use crate::condition::HelperError;

/// The names a condition or template reads: the variables flattened, then the facts, then the
/// owed variables, then `variables`, `event`, `tool_input`, `source` and `project`. No variable
/// answers for a fact.
pub(super) fn context_map(
    input: &PassInput<'_>,
    facts: &Map<String, Json>,
    variables: &Map<String, Json>,
) -> Map<String, Json> {
    let mut context = variables.clone();
    context.retain(|name, _| !is_fact_name(name));
    context.extend(
        facts
            .iter()
            .map(|(name, value)| (name.clone(), value.clone())),
    );
    context.extend(task_variables(facts));
    for name in ["variables", "event", "tool_input", "source", "project"] {
        context.insert(
            name.to_owned(),
            named(input, facts, variables, name).unwrap_or(Json::Null),
        );
    }
    context
}

fn task_variables(facts: &Map<String, Json>) -> impl Iterator<Item = (String, Json)> + '_ {
    TASK_VARIABLE_DEFAULTS
        .into_iter()
        .map(|(name, default)| (name.to_owned(), task_variable(facts, name, default)))
}

fn task_variable(facts: &Map<String, Json>, name: &str, default: bool) -> Json {
    facts
        .get(name)
        .and_then(Json::as_bool)
        .unwrap_or(default)
        .into()
}

/// The rule `tool_input` as a helper's default argument (safe_evaluator.py:706, :719): when it
/// is unavailable, reading it raises.
pub(super) fn rule_input(
    input: Option<&Map<String, Json>>,
) -> Result<Option<&Map<String, Json>>, HelperError> {
    input.map(Some).ok_or(HelperError::Exception)
}

/// One name of [`context_map`].
pub(super) fn named(
    input: &PassInput<'_>,
    facts: &Map<String, Json>,
    variables: &Map<String, Json>,
    name: &str,
) -> Option<Json> {
    if let Some((_, default)) = TASK_VARIABLE_DEFAULTS.iter().find(|(key, _)| *key == name) {
        return Some(task_variable(facts, name, *default));
    }
    Some(match name {
        "variables" => Json::Object(
            variables
                .clone()
                .into_iter()
                .chain(task_variables(facts))
                .collect(),
        ),
        "event" => json!({
            "event_type": input.event_type,
            "data": input.data,
            "metadata": input.metadata,
            "source": null,
        }),
        // Unavailable, it names nothing: a read fails as Python's `UnavailableToolInput` does.
        "tool_input" => Json::Object(super::super::selection::rule_tool_input(input.data)?),
        "source" => Json::Null,
        "project" => variables.get("project").cloned().unwrap_or(Json::Null),
        other => match facts.get(other) {
            Some(fact) => fact.clone(),
            None if is_fact_name(other) => return None,
            None => variables.get(other)?.clone(),
        },
    })
}
