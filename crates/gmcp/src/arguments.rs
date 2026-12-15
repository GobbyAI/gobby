//! Checks and converts tool arguments against the schemas `tools/list` serves, as Python's
//! wrapper does before a tool runs.

use std::sync::LazyLock;

use rmcp::model::JsonObject;
use serde_json::{Map, Value};

use crate::server::TOOLS_LIST;

static TOOLS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(TOOLS_LIST).expect("the embedded tool list is JSON"));

/// Pydantic's detail for a missing argument when the call has none at all.
const NO_ARGUMENTS: &str = " [type=missing, input_value={}, input_type=dict]\n    For further information visit https://errors.pydantic.dev/2.12/v/missing";

/// Every argument `tool` declares, converted, with its default when the call omits it.
/// Undeclared arguments are dropped. The error is the text of an error result.
pub fn validate(tool: &str, arguments: &JsonObject) -> Result<Value, String> {
    let schema = TOOLS["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["name"] == tool)
        .map(|entry| &entry["inputSchema"])
        .ok_or_else(|| format!("Unknown tool: {tool}"))?;
    let required = schema["required"].as_array();
    let mut checked = Map::new();
    let mut problems = Vec::new();
    for (key, property) in schema["properties"].as_object().into_iter().flatten() {
        let outcome = match arguments.get(key) {
            Some(value) => convert(property, &parse_text(property, value))
                .ok_or_else(|| format!("Input should be {}", expected(property))),
            None if required.is_some_and(|keys| keys.iter().any(|name| name == key)) => {
                let detail = if arguments.is_empty() {
                    NO_ARGUMENTS
                } else {
                    ""
                };
                Err(format!("Field required{detail}"))
            }
            None => Ok(property["default"].clone()),
        };
        match outcome {
            Ok(value) => {
                checked.insert(key.clone(), value);
            }
            Err(problem) => problems.push(format!("{key}\n  {problem}")),
        }
    }
    if problems.is_empty() {
        return Ok(Value::Object(checked));
    }
    let plural = if problems.len() == 1 { "" } else { "s" };
    Err(format!(
        "Error executing tool {tool}: {} validation error{plural} for {tool}Arguments\n{}",
        problems.len(),
        problems.join("\n")
    ))
}

/// Text for an argument that is not a plain string is read as JSON when it holds a list, an
/// object or null. The Python SDK does this for optional strings too.
fn parse_text(schema: &Value, value: &Value) -> Value {
    if schema["type"] != "string"
        && let Some(text) = value.as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(text)
        && (parsed.is_array() || parsed.is_object() || parsed.is_null())
    {
        return parsed;
    }
    value.clone()
}

/// `value` as `schema` takes it, or `None` when it does not fit.
fn convert(schema: &Value, value: &Value) -> Option<Value> {
    if let Some(options) = schema["anyOf"].as_array() {
        let fits: Vec<Value> = options
            .iter()
            .filter_map(|option| convert(option, value))
            .collect();
        // An option that takes the value unchanged wins over one that converts it.
        return if fits.contains(value) {
            Some(value.clone())
        } else {
            fits.into_iter().next()
        };
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        return None;
    }
    match schema["type"].as_str() {
        None => Some(value.clone()),
        Some("string") => value.is_string().then(|| value.clone()),
        Some("null") => value.is_null().then(|| value.clone()),
        Some("boolean") => boolean(value).map(Value::from),
        Some("integer") => integer(value),
        Some("number") => number(value).map(Value::from),
        Some("array") => value
            .as_array()?
            .iter()
            .map(|item| convert(&schema["items"], item))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        Some("object") => {
            let entries = value.as_object()?;
            let entry_schema = &schema["additionalProperties"];
            if !entry_schema.is_object() {
                return Some(value.clone());
            }
            entries
                .iter()
                .map(|(key, entry)| Some((key.clone(), convert(entry_schema, entry)?)))
                .collect::<Option<Map<_, _>>>()
                .map(Value::Object)
        }
        Some(_) => None,
    }
}

fn boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) if number.as_f64() == Some(0.0) => Some(false),
        Value::Number(number) if number.as_f64() == Some(1.0) => Some(true),
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

fn integer(value: &Value) -> Option<Value> {
    match value {
        Value::Bool(flag) => Some(Value::from(i64::from(*flag))),
        Value::Number(number) if number.is_f64() => {
            let whole = number.as_f64().filter(|number| number.fract() == 0.0)?;
            format!("{whole:.0}").parse::<i64>().ok().map(Value::from)
        }
        Value::Number(_) => Some(value.clone()),
        Value::String(text) => {
            let text = text.trim();
            let whole = match text.split_once('.') {
                Some((whole, zeros))
                    if !zeros.is_empty() && zeros.bytes().all(|byte| byte == b'0') =>
                {
                    whole
                }
                Some(_) => return None,
                None => text,
            };
            let digits = whole.strip_prefix(['+', '-']).unwrap_or(whole);
            if !underscores_separate(digits) {
                return None;
            }
            whole.replace('_', "").parse::<i64>().ok().map(Value::from)
        }
        _ => None,
    }
}

/// Whether every underscore in `text` stands alone between two other characters.
fn underscores_separate(text: &str) -> bool {
    !text.starts_with('_') && !text.ends_with('_') && !text.contains("__")
}

/// JSON has no infinity or NaN, so text naming one does not fit.
fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::Number(number) => number.as_f64(),
        // Python trims plain text only; underscored text with padding does not fit.
        Value::String(text) if text.contains('_') => underscores_separate(text)
            .then(|| text.replace('_', "").parse().ok())
            .flatten(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
    .filter(|number| number.is_finite())
}

/// The types or values `schema` takes, for an error message.
fn expected(schema: &Value) -> String {
    if let Some(options) = schema["anyOf"].as_array() {
        return options
            .iter()
            .map(expected)
            .collect::<Vec<_>>()
            .join(" or ");
    }
    let kind = schema["type"].as_str().unwrap_or("any value");
    if let Some(allowed) = schema["enum"].as_array() {
        return format!("one of {}", Value::from(allowed.clone()));
    }
    let entries = match kind {
        "array" => &schema["items"],
        "object" => &schema["additionalProperties"],
        _ => &Value::Null,
    };
    if entries["type"].is_string() {
        format!("{kind} of {}", expected(entries))
    } else {
        kind.to_owned()
    }
}
