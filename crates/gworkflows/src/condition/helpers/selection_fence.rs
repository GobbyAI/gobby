use std::sync::Arc;

use gobby_core::session_ref::python_uuid;
use serde_json::{Map, Value as Json};

use super::bind;
use crate::condition::value::Value;
use crate::condition::{Args, HelperError};

pub(crate) enum SelectionTarget {
    Unknown,
    Known(String),
    Alias(Arc<str>),
}

pub(crate) fn selection_target(args: &Args) -> Result<SelectionTarget, HelperError> {
    let [task_ref] = bind(args, &["task_ref"])?;
    let Value::Str(reference) = task_ref else {
        return Ok(SelectionTarget::Unknown);
    };
    if reference.is_empty() {
        return Ok(SelectionTarget::Unknown);
    }
    Ok(match python_uuid(&reference) {
        Some(id) => SelectionTarget::Known(id),
        None => SelectionTarget::Alias(reference),
    })
}

pub(crate) fn pending_selection_fence_calls(
    variables: &Map<String, Json>,
    target: Option<&str>,
) -> Value {
    let active = variables.get("active_task_id").and_then(Json::as_str);
    if target.is_some() && target == active {
        return Value::List(Vec::new());
    }
    let Some(bindings) = variables
        .get("task_tool_bindings")
        .and_then(Json::as_object)
    else {
        return Value::List(Vec::new());
    };
    let mut pending = bindings
        .iter()
        .filter_map(|(call_id, binding)| {
            let binding = binding.as_object()?;
            let task_id = binding.get("task_id")?;
            (binding.get("pending").and_then(Json::as_bool) == Some(true)
                && binding.get("fences_switch").and_then(Json::as_bool) == Some(true)
                && !task_id.is_null()
                && target.is_none_or(|target| task_id.as_str() != Some(target)))
            .then_some(call_id.as_str())
        })
        .collect::<Vec<_>>();
    pending.sort_unstable();
    Value::List(
        pending
            .into_iter()
            .map(|id| Value::Str(id.into()))
            .collect(),
    )
}
