//! The names a rule condition or template reads, split from the pass.

use chrono::{DateTime, FixedOffset};
use gobby_core::json::Json as PythonJson;
use serde_json::{Map, Value as Json, json};

use super::super::eval_context::{TASK_VARIABLE_DEFAULTS, is_fact_name};
use super::super::lifecycle::state::{BLOCK_SCOPES, agent_context_key};
use super::PassInput;
use crate::condition::HelperError;
use crate::event::{HookEvent, HookLifecycle};

/// The names the pass binds itself (evaluation.py:565-583). No variable answers for them.
const BOUND: [&str; 6] = [
    "variables",
    "event",
    "tool_input",
    "source",
    "project",
    "block_state",
];

/// The names a condition or template reads: the variables flattened, then the facts, then the
/// owed variables, then the bound names. No variable answers for a fact or a bound name.
pub(super) fn context_map(
    input: &PassInput<'_>,
    facts: &Map<String, Json>,
    variables: &Map<String, Json>,
    source: Option<&str>,
    event: &Json,
) -> Map<String, Json> {
    let mut context = variables.clone();
    context.retain(|name, _| !is_fact_name(name));
    context.extend(
        facts
            .iter()
            .map(|(name, value)| (name.clone(), value.clone())),
    );
    context.extend(task_variables(facts));
    for name in BOUND {
        context.insert(
            name.to_owned(),
            named(input, facts, variables, source, event, name).unwrap_or(Json::Null),
        );
    }
    context
}

/// Project and normalization come from the admitted pass. The prepared hook carries the
/// adapter's other fields, including the daemon's compact and active-task enrichment.
pub(super) fn event_value(
    input: &PassInput<'_>,
    hook: Option<&HookEvent>,
    source: Option<&str>,
) -> Json {
    let mut event = json!({
        "event_type": input.event_type,
        "data": input.data,
        "metadata": input.metadata,
        "source": source,
        "project_id": input.project_id,
        "session_id": hook.map(|hook| hook.session_id.as_str()),
        "timestamp": hook.and_then(|hook| timestamp_text(hook.timestamp)),
        "machine_id": hook.and_then(|hook| hook.machine_id.as_deref()),
        "cwd": hook.and_then(|hook| hook.cwd.as_deref()),
        "user_id": hook.and_then(|hook| hook.user_id.as_deref()),
        "task_id": hook.and_then(|hook| hook.task_id.as_deref()),
        "workflow_id": hook.and_then(|hook| hook.workflow_id.as_deref()),
    });
    let default_lifecycle = HookLifecycle::default();
    let lifecycle = hook.map_or(&default_lifecycle, |hook| &hook.lifecycle);
    if let Some(event) = event.as_object_mut() {
        event.extend(lifecycle.wire_fields().into_iter().map(|(name, value)| {
            let value = match value {
                PythonJson::Str(text) => Json::String(text),
                PythonJson::Bool(flag) => Json::Bool(flag),
                PythonJson::Int(digits) => digits
                    .parse::<i64>()
                    .map(Json::from)
                    .or_else(|_| digits.parse::<u64>().map(Json::from))
                    .unwrap_or(Json::String(digits)),
                _ => Json::Null,
            };
            (name, value)
        }));
    }
    event
}

fn timestamp_text(timestamp: time::OffsetDateTime) -> Option<String> {
    let micros = timestamp.microsecond();
    let offset = FixedOffset::east_opt(timestamp.offset().whole_seconds())?;
    let instant = DateTime::from_timestamp(timestamp.unix_timestamp(), micros * 1_000)?;
    let format = if micros == 0 {
        "%Y-%m-%d %H:%M:%S%:z"
    } else {
        "%Y-%m-%d %H:%M:%S%.6f%:z"
    };
    Some(instant.with_timezone(&offset).format(format).to_string())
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

/// `evaluation.block_state` (core.py:421): the issuing agent context's block scope. The main
/// agent's scope is the flat variables; a subagent's is its `_last_blocked_scopes` slot, empty
/// until that context is first blocked.
fn block_state(input: &PassInput<'_>, variables: &Map<String, Json>) -> Json {
    let context = agent_context_key(input.data);
    if context.is_empty() {
        return Json::Object(variables.clone());
    }
    variables
        .get(BLOCK_SCOPES)
        .and_then(Json::as_object)
        .and_then(|scopes| scopes.get(&context))
        .filter(|scope| scope.is_object())
        .cloned()
        .unwrap_or_else(|| Json::Object(Map::new()))
}

/// The rule `tool_input` as a helper's default argument (safe_evaluator.py:706, :719): when it
/// is unavailable, reading it raises.
pub(super) fn rule_input(
    input: Option<&Map<String, Json>>,
) -> Result<Option<&Map<String, Json>>, HelperError> {
    input.map(Some).ok_or(HelperError::Exception)
}

/// One name of [`context_map`]. `source` is the admitted session source, never the payload's.
pub(super) fn named(
    input: &PassInput<'_>,
    facts: &Map<String, Json>,
    variables: &Map<String, Json>,
    source: Option<&str>,
    event: &Json,
    name: &str,
) -> Option<Json> {
    if let Some((_, default)) = TASK_VARIABLE_DEFAULTS.iter().find(|(key, _)| *key == name) {
        return Some(task_variable(facts, name, *default));
    }
    let source = source.map_or(Json::Null, |source| Json::String(source.to_owned()));
    Some(match name {
        "variables" => Json::Object(
            variables
                .clone()
                .into_iter()
                .chain(task_variables(facts))
                .collect(),
        ),
        "event" => event.clone(),
        // Unavailable, it names nothing: a read fails as Python's `UnavailableToolInput` does.
        "tool_input" => Json::Object(super::super::selection::rule_tool_input(input.data)?),
        "source" => source,
        "project" => variables.get("project").cloned().unwrap_or(Json::Null),
        "block_state" => block_state(input, variables),
        other => match facts.get(other) {
            Some(fact) => fact.clone(),
            None if is_fact_name(other) => return None,
            None => variables.get(other)?.clone(),
        },
    })
}
