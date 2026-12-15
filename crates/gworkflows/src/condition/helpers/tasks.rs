use uuid::Uuid;

use super::{bind, text};
use crate::condition::rule_queries::{TaskQueries, TaskRecord};
use crate::condition::value::{Value, str_value, truthy};
use crate::condition::{Args, HelperError};
use crate::normalize::pyre::py_strip;

/// Whether the rule pass dispatches this helper through its task reader.
pub fn is_task_helper(name: &str) -> bool {
    matches!(
        name,
        "all_tasks_have_label"
            | "task_has_no_commits"
            | "task_label_update_allowed"
            | "task_needs_human_review"
            | "task_state_in"
            | "task_type_in"
    )
}

/// Dispatch a task rule helper, or return `None` for names outside this family.
pub async fn call_task_helper(
    queries: &mut (impl TaskQueries + ?Sized),
    name: &str,
    args: &Args,
) -> Option<Result<Value, HelperError>> {
    let result = match name {
        "task_has_no_commits" => task_for_argument(queries, args)
            .await
            .map(|task| task.is_some_and(|task| !task.has_linked_commits)),
        "all_tasks_have_label" => all_tasks_have_label(queries, args).await,
        "task_needs_human_review" => task_for_argument(queries, args)
            .await
            .map(|task| task.is_some_and(|task| task.projected_state == "escalated")),
        "task_state_in" => task_state_in(queries, args).await,
        "task_type_in" => task_type_in(queries, args).await,
        "task_label_update_allowed" => task_label_update_allowed(queries, args).await,
        _ => return None,
    };
    Some(result.map(Value::Bool))
}

async fn task_for_argument(
    queries: &mut (impl TaskQueries + ?Sized),
    args: &Args,
) -> Result<Option<TaskRecord>, HelperError> {
    let [task_id] = bind(args, &["task_id"])?;
    task_if_present(queries, &task_id).await
}

async fn task_if_present(
    queries: &mut (impl TaskQueries + ?Sized),
    task_id: &Value,
) -> Result<Option<TaskRecord>, HelperError> {
    if !truthy(task_id) {
        return Ok(None);
    }
    queries.task(&task_reference(task_id)?).await
}

async fn all_tasks_have_label(
    queries: &mut (impl TaskQueries + ?Sized),
    args: &Args,
) -> Result<bool, HelperError> {
    let [ids, label] = bind(args, &["task_id_or_ids", "label"])?;
    let Some(label) = text(&label).filter(|label| !label.is_empty()) else {
        return Ok(false);
    };
    let ids = task_references(ids)?;
    if ids.is_empty() {
        return Ok(false);
    }
    for reference in ids {
        let Some(task) = queries.task(&reference).await? else {
            return Ok(false);
        };
        if !task.labels.iter().any(|stored| stored == label) {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn task_state_in(
    queries: &mut (impl TaskQueries + ?Sized),
    args: &Args,
) -> Result<bool, HelperError> {
    let (task_id, states) = bind_variadic(args, "task_id")?;
    if states.is_empty() {
        return Ok(false);
    }
    let Some(task) = task_if_present(queries, task_id).await? else {
        return Ok(false);
    };
    Ok(states
        .iter()
        .filter_map(text)
        .any(|state| normalized_name(state) == task.projected_state))
}

async fn task_type_in(
    queries: &mut (impl TaskQueries + ?Sized),
    args: &Args,
) -> Result<bool, HelperError> {
    let (ids, types) = bind_variadic(args, "task_id_or_ids")?;
    let types: Vec<_> = types.iter().filter_map(text).map(normalized_name).collect();
    if types.is_empty() {
        return Ok(false);
    }
    for reference in task_references(ids.clone())? {
        let Some(task) = queries.task(&reference).await? else {
            continue;
        };
        if task
            .task_type
            .as_deref()
            .is_some_and(|task_type| types.contains(&normalized_name(task_type)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn task_label_update_allowed(
    queries: &mut (impl TaskQueries + ?Sized),
    args: &Args,
) -> Result<bool, HelperError> {
    let [session_id, tool_input] = bind(args, &["session_id", "tool_input"])?;
    let (Some(session_id), Value::Dict(tool_input)) = (text(&session_id), tool_input) else {
        return Ok(false);
    };
    if session_id.is_empty() {
        return Ok(false);
    }
    let field = |key: &str| tool_input.get(&Value::Str(key.into())).ok().flatten();
    let (Some(reference @ Value::Str(_)), Some(Value::List(labels))) =
        (field("task_id"), field("labels"))
    else {
        return Ok(false);
    };
    if labels.iter().any(|label| text(label).is_none())
        || tool_input.iter().any(|(key, value)| {
            !matches!(value, Value::None)
                && !matches!(
                    text(key),
                    Some("task_id" | "labels" | "server_name" | "tool_name")
                )
        })
    {
        return Ok(false);
    }
    match queries
        .label_update_allowed(session_id, &task_reference(reference)?)
        .await
    {
        Ok(allowed) => Ok(allowed),
        Err(error @ (HelperError::Deadline | HelperError::Cancelled)) => Err(error),
        Err(_) => Ok(false),
    }
}

fn bind_variadic<'a>(
    args: &'a Args,
    parameter: &str,
) -> Result<(&'a Value, &'a [Value]), HelperError> {
    match (args.positional.split_first(), args.keywords.as_slice()) {
        (Some((task_id, rest)), []) => Ok((task_id, rest)),
        (None, [(name, task_id)]) if name.as_ref() == parameter => Ok((task_id, &[])),
        _ => Err(HelperError::Exception),
    }
}

fn normalized_name(name: &str) -> String {
    py_strip(name).to_lowercase()
}

fn task_references(value: Value) -> Result<Vec<String>, HelperError> {
    match value {
        Value::None => Ok(Vec::new()),
        Value::Str(_) | Value::Int(_) | Value::Bool(_) | Value::Bytes(_) => {
            Ok(vec![task_reference(&value)?])
        }
        value => value
            .into_iter_values()
            .unwrap_or_default()
            .iter()
            .filter(|value| !matches!(value, Value::None))
            .map(task_reference)
            .collect(),
    }
}

fn task_reference(value: &Value) -> Result<String, HelperError> {
    if let Value::Bytes(bytes) = value
        && let Ok(id) = Uuid::from_slice(bytes)
    {
        return Ok(id.to_string());
    }
    let reference = str_value(value).map_err(|_| HelperError::Exception)?;
    if matches!(value, Value::Bool(_) | Value::Int(_)) {
        return Ok(format!("#{reference}"));
    }
    Ok(reference)
}

#[cfg(test)]
#[path = "tasks/tests.rs"]
mod tests;
