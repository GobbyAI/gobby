use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Map, Value as Json};

use super::{Args, HelperError, Value, bind, bind_with, instruction_is_loaded};
use crate::condition::value::{is_space, str_value, truthy};

pub(crate) fn missing_claimed_task_extra_skills(
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [] = bind(args, &[])?;
    Ok(Value::List(
        missing_extras(variables)
            .map(|item| Value::Str(Arc::from(item)))
            .collect(),
    ))
}

pub(crate) fn first_unloaded_instruction(
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [references] = bind(args, &["references"])?;
    let loaded = |identity: &str| instruction_is_loaded(identity, |key| variables.get(key));
    if let Value::Str(name) = &references {
        return Ok(if loaded(name) {
            Value::None
        } else {
            references
        });
    }
    if !truthy(&references) {
        return Ok(Value::None);
    }
    let items = references
        .into_iter_values()
        .map_err(|_| HelperError::Exception)?;
    for item in items {
        let is_loaded = match &item {
            Value::Str(name) => loaded(name),
            _ => loaded(&str_value(&item).map_err(|_| HelperError::Exception)?),
        };
        if !is_loaded {
            return Ok(item);
        }
    }
    Ok(Value::None)
}

pub(crate) fn context_instructions(
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [core] = bind_with(args, &["core"], 0)?;
    let mut owed = Vec::new();
    if truthy(&core) {
        for item in core
            .into_iter_values()
            .map_err(|_| HelperError::Exception)?
        {
            if let Value::Str(name) = item
                && !name.is_empty()
            {
                owed.push(name);
            }
        }
    }
    for key in ["_seat_procedure", "_seat_references", "required_skills"] {
        match variables.get(key) {
            Some(Json::String(name)) if !name.is_empty() => owed.push(Arc::from(name.as_str())),
            Some(Json::Array(names)) => owed.extend(
                names
                    .iter()
                    .filter_map(Json::as_str)
                    .filter(|name| !name.is_empty())
                    .map(Arc::from),
            ),
            _ => {}
        }
    }
    owed.extend(missing_extras(variables).map(Arc::from));
    let mut unavailable = HashSet::new();
    if let Some(Json::Array(items)) = variables.get("unavailable_instructions") {
        for item in items {
            match item {
                // Python constructs a set from the whole list, including malformed items.
                Json::Array(_) | Json::Object(_) => return Err(HelperError::Exception),
                Json::String(name) => {
                    unavailable.insert(name.as_str());
                }
                _ => {}
            }
        }
    }
    let mut seen = HashSet::new();
    let mut pending = Vec::new();
    for item in owed {
        if !unavailable.contains(item.as_ref())
            && !instruction_is_loaded(item.as_ref(), |key| variables.get(key))
            && seen.insert(Arc::clone(&item))
        {
            pending.push(Value::Str(item));
        }
    }
    Ok(Value::List(pending))
}

fn missing_extras(variables: &Map<String, Json>) -> impl Iterator<Item = &str> {
    let unresolved: HashSet<_> =
        trimmed_names(variables.get("unresolvable_claimed_task_extra_skills")).collect();
    trimmed_names(variables.get("claimed_task_extra_skills")).filter(move |name| {
        !unresolved.contains(name) && !instruction_is_loaded(name, |key| variables.get(key))
    })
}

fn trimmed_names(value: Option<&Json>) -> impl Iterator<Item = &str> {
    value
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(Json::as_str)
        .map(|name| name.trim_matches(is_space))
        .filter(|name| !name.is_empty())
}
