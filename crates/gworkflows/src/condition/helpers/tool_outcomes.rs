use gobby_core::tool_error_text::MAX_HASH_NORMALIZATION_DEPTH;
use gobby_core::tool_outcomes::hook_event_tool_outcome;
use num_traits::ToPrimitive;
use serde_json::{Map, Number, Value as Json};

use super::{Args, HelperError, Value, bind};
use crate::condition::value::{Dict, str_value};
use crate::evidence::tool_errors;

pub(crate) fn has_open_tool_error(
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [tool, arguments] = bind(args, &["tool", "arguments"])?;
    let (Value::Str(tool), Value::Dict(arguments)) = (tool, arguments) else {
        return Ok(Value::Bool(false));
    };
    let arguments = argument_map(&arguments, 0)?;
    let records = variables.get("open_tool_errors").unwrap_or(&Json::Null);
    Ok(Value::Bool(tool_errors::has_open_tool_error(
        records, &tool, &arguments,
    )))
}

pub(crate) fn tool_call_matches(
    data: &Map<String, Json>,
    metadata: &Map<String, Json>,
    args: &Args,
    expected: bool,
) -> Result<Value, HelperError> {
    let [] = bind(args, &[])?;
    let outcome =
        hook_event_tool_outcome(&Json::Object(data.clone()), &Json::Object(metadata.clone()));
    Ok(Value::Bool(outcome.succeeded() == Some(expected)))
}

fn argument_map(dict: &Dict, depth: usize) -> Result<Map<String, Json>, HelperError> {
    let mut object = Map::new();
    for (key, value) in dict.iter() {
        if !matches!(key, Value::Str(_)) {
            // Keys are stringified before Python's depth cutoff. Validate the
            // key independently so the hash bridge only accepts supported kinds.
            argument_value(key, 0)?;
        }
        let key = str_value(key).map_err(|_| HelperError::Exception)?;
        // The canonical hash sorts the resulting strings. Keeping Dict's
        // insertion order here gives identical last-wins behavior on ties.
        object.insert(key, argument_value(value, depth + 1)?);
    }
    Ok(object)
}

fn argument_value(value: &Value, depth: usize) -> Result<Json, HelperError> {
    Ok(match value {
        Value::None => Json::Null,
        Value::Bool(value) => Json::Bool(*value),
        Value::Str(value) => Json::String(value.to_string()),
        Value::Int(value) => Json::Number(
            value
                .to_i64()
                .map(Number::from)
                .or_else(|| value.to_u64().map(Number::from))
                .ok_or(HelperError::Exception)?,
        ),
        Value::Float(value) => {
            Json::Number(Number::from_f64(*value).ok_or(HelperError::Exception)?)
        }
        // The hash sees only the type marker at the limit. A tuple cannot
        // share the list marker, even though both serialize as arrays earlier.
        Value::Tuple(_) if depth >= MAX_HASH_NORMALIZATION_DEPTH => {
            return Err(HelperError::Exception);
        }
        Value::List(_) if depth >= MAX_HASH_NORMALIZATION_DEPTH => Json::Array(Vec::new()),
        Value::Dict(_) if depth >= MAX_HASH_NORMALIZATION_DEPTH => Json::Object(Map::new()),
        Value::List(items) | Value::Tuple(items) => Json::Array(
            items
                .iter()
                .map(|item| argument_value(item, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        Value::Dict(dict) => Json::Object(argument_map(dict, depth)?),
        _ => return Err(HelperError::Exception),
    })
}
