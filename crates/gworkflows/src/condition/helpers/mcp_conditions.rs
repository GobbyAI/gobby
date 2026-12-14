use serde_json::{Map, Value as Json};

use super::{Args, HelperError, Value, bind, bind_with};
use crate::condition::value::{Dict, contains, py_eq, truthy};

pub(crate) fn mcp_called(variables: &Map<String, Json>, args: &Args) -> Result<Value, HelperError> {
    let [server, tool] = bind_with(args, &["server", "tool"], 1)?;
    let calls = match variables.get("mcp_calls") {
        Some(Json::Object(calls)) => Some(calls),
        Some(_) => return Ok(Value::Bool(false)),
        None => None,
    };
    let Some(calls) = lookup(calls, &server)? else {
        return Ok(Value::Bool(false));
    };
    let calls = condition_value(calls)?;
    let called = if truthy(&tool) {
        contains(&tool, &calls).map_err(|_| HelperError::Exception)?
    } else {
        truthy(&calls)
    };
    Ok(Value::Bool(called))
}

pub(crate) fn mcp_result_is_null(
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [server, tool] = bind(args, &["server", "tool"])?;
    Ok(Value::Bool(matches!(
        result(variables, &server, &tool)?,
        None | Some(Json::Null)
    )))
}

pub(crate) fn mcp_failed(variables: &Map<String, Json>, args: &Args) -> Result<Value, HelperError> {
    let [server, tool] = bind(args, &["server", "tool"])?;
    let Some(Json::Object(result)) = result(variables, &server, &tool)? else {
        return Ok(Value::Bool(false));
    };
    let failed = matches!(result.get("success"), Some(Json::Bool(false)))
        || truthy(&condition_value(
            result.get("error").unwrap_or(&Json::Null),
        )?)
        || result.get("status").and_then(Json::as_str) == Some("failed");
    Ok(Value::Bool(failed))
}

pub(crate) fn mcp_result_has(
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [server, tool, field, value] = bind(args, &["server", "tool", "field", "value"])?;
    let Some(Json::Object(result)) = result(variables, &server, &tool)? else {
        return Ok(Value::Bool(false));
    };
    let stored = lookup(Some(result), &field)?.unwrap_or(&Json::Null);
    Ok(Value::Bool(
        py_eq(&condition_value(stored)?, &value).map_err(|_| HelperError::Exception)?,
    ))
}

fn condition_value(value: &Json) -> Result<Value, HelperError> {
    Value::from_json(value).map_err(|_| HelperError::Exception)
}

fn lookup<'a>(
    object: Option<&'a Map<String, Json>>,
    key: &Value,
) -> Result<Option<&'a Json>, HelperError> {
    if let Value::Str(key) = key {
        return Ok(object.and_then(|object| object.get(key.as_ref())));
    }
    // JSON keys are strings. An empty Python dictionary still checks hashability.
    Dict::new().get(key).map_err(|_| HelperError::Exception)?;
    Ok(None)
}

fn result<'a>(
    variables: &'a Map<String, Json>,
    server: &Value,
    tool: &Value,
) -> Result<Option<&'a Json>, HelperError> {
    let results = match variables.get("mcp_results") {
        Some(Json::Object(results)) => Some(results),
        Some(_) => return Ok(None),
        None => None,
    };
    let server_results = match lookup(results, server)? {
        Some(Json::Object(server_results)) => Some(server_results),
        Some(_) => return Ok(None),
        // Python defaults a missing server to {}, so it still hashes the tool.
        None => None,
    };
    lookup(server_results, tool)
}
