mod catalog;

use std::path::PathBuf;

use serde_json::{Map, Value as Json};
use uuid::Uuid;

use super::projection::{
    CheckoutSources, is_shell_only, projected_definition_pins as project_pins,
};
use crate::condition::helpers::bind_with;
use crate::condition::value::{Dict, Value, truthy};
use crate::condition::{Args, HelperError};
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

fn arguments(args: &Args) -> Result<[Value; 2], HelperError> {
    bind_with(args, &["tool_input", "event_data"], 0)
}

pub(crate) fn without_project(args: &Args) -> Result<Value, HelperError> {
    arguments(args)?;
    Ok(Value::List(Vec::new()))
}

pub(crate) fn projected_definition_pins<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    project: Option<Uuid>,
    // The rule's `tool_input`; an error when it is unavailable, raised only if read.
    context_tool_input: Result<Option<&Map<String, Json>>, HelperError>,
    context_event_data: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [tool_input, event_data] = arguments(args)?;
    let Some(project) = project else {
        return Ok(Value::List(Vec::new()));
    };

    let tool_input = if matches!(tool_input, Value::None) {
        let input = context_tool_input?
            .filter(|input| !input.is_empty())
            .or_else(|| {
                context_event_data
                    .get("arguments")
                    .and_then(Json::as_object)
            });
        json_object(
            input
                .into_iter()
                .flatten()
                .map(|(key, value)| (key.as_str(), value)),
        )?
    } else {
        tool_input
    };
    let event_data = if truthy(&event_data) {
        event_data
    } else {
        json_object(
            ["canonical_file_paths", "tool_input", "tool_name"]
                .into_iter()
                .filter_map(|key| context_event_data.get(key).map(|value| (key, value))),
        )?
    };
    // A shell call projects nothing, wherever it runs, so it needs no checkout.
    if is_shell_only(&tool_input, &event_data) {
        return Ok(Value::List(Vec::new()));
    }
    let root = checkout_root(reads, project)?;
    let mut files = CheckoutSources(root.clone());
    let root = root.to_str().ok_or(HelperError::UnavailableReader)?;
    let pins = project_pins(
        &mut files,
        Some(root),
        &tool_input,
        &event_data,
        catalog::names,
    )
    .ok_or(HelperError::UnavailableReader)?;
    Ok(Value::List(
        pins.into_iter().map(|pin| Value::Str(pin.into())).collect(),
    ))
}

fn json_object<'a>(
    fields: impl Iterator<Item = (&'a str, &'a Json)>,
) -> Result<Value, HelperError> {
    let mut dict = Dict::new();
    for (key, value) in fields {
        let value = Value::from_json(value).map_err(|_| HelperError::Exception)?;
        dict.insert(Value::Str(key.into()), value)
            .map_err(|_| HelperError::Exception)?;
    }
    Ok(Value::Dict(dict))
}

fn checkout_root<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    project: Uuid,
) -> Result<PathBuf, HelperError> {
    if reads.node_origin() {
        return Err(HelperError::UnavailableReader);
    }
    let cwd = reads.delivery_cwd().ok_or(HelperError::UnavailableReader)?;
    let cwd = reads
        .checkout_probe(cwd)
        .map_err(|_| HelperError::UnavailableReader)?;
    let root = reads
        .admitted_project_root(project)
        .map_err(|_| HelperError::UnavailableReader)?
        .ok_or(HelperError::UnavailableReader)?;
    if reads
        .checkout_root(&cwd)
        .map_err(|_| HelperError::UnavailableReader)?
        .is_some_and(|checkout| checkout != root)
    {
        return Err(HelperError::UnavailableReader);
    }
    Ok(root)
}
