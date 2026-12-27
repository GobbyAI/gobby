use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};

use crate::agent_spawn::request::SpawnArgs;

use super::Failure;

const BODY_LIMIT: usize = 2 * 1024 * 1024;

pub(super) struct Input {
    pub task_ref: String,
    pub web_chat: bool,
    pub args: SpawnArgs,
}

fn invalid(kind: &str, location: &[Value], message: &str, input: &Value) -> Value {
    json!({"type": kind, "loc": location, "msg": message, "input": input})
}

pub(super) async fn read(body: Body) -> Result<Value, Failure> {
    let bytes = to_bytes(body, BODY_LIMIT)
        .await
        .map_err(|_| Failure::detail(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"))?;
    if bytes.is_empty() {
        return Err(Failure::validation(vec![invalid(
            "missing",
            &[json!("body")],
            "Field required",
            &Value::Null,
        )]));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        let offset = bytes
            .split_inclusive(|byte| *byte == b'\n')
            .take(error.line().saturating_sub(1))
            .map(<[u8]>::len)
            .sum::<usize>()
            + if error.is_eof() {
                error.column()
            } else {
                error.column().saturating_sub(1)
            };
        let position = String::from_utf8_lossy(&bytes[..offset.min(bytes.len())])
            .chars()
            .count();
        let error = error.to_string();
        let message = if error.starts_with("EOF while parsing an object")
            || error.starts_with("key must be a string")
        {
            "Expecting property name enclosed in double quotes"
        } else if error.starts_with("expected `:`") {
            "Expecting ':' delimiter"
        } else if error.starts_with("expected `,` or") {
            "Expecting ',' delimiter"
        } else if error.starts_with("trailing characters") {
            "Extra data"
        } else {
            "Expecting value"
        };
        Failure::validation(vec![json!({
            "type": "json_invalid", "loc": ["body", position], "msg": "JSON decode error",
            "input": {}, "ctx": {"error": message},
        })])
    })
}

enum Field {
    RequiredString,
    String,
    Bool { nullable: bool },
    Number,
    Choices(&'static [&'static str], &'static str),
    StringList,
    Effort,
}

const FIELDS: &[(&str, Field)] = &[
    ("task_id", Field::RequiredString),
    ("claim", Field::Bool { nullable: false }),
    ("agent_name", Field::RequiredString),
    ("prompt", Field::String),
    ("web_chat", Field::Bool { nullable: false }),
    (
        "network",
        Field::Choices(&["none", "trusted"], "'none' or 'trusted'"),
    ),
    (
        "checkout_mode",
        Field::Choices(
            &["none", "worktree", "clone"],
            "'none', 'worktree' or 'clone'",
        ),
    ),
    ("provider", Field::String),
    ("model", Field::String),
    ("reasoning_effort", Field::Effort),
    ("reasoning_required", Field::Bool { nullable: true }),
    ("workflow", Field::String),
    ("branch_name", Field::String),
    ("base_branch", Field::String),
    ("timeout", Field::Number),
    ("extra_write_paths", Field::StringList),
    ("write_paths_reason", Field::String),
    ("machine", Field::String),
];

fn bool_value(value: &Value) -> Option<bool> {
    if let Some(value) = value.as_bool() {
        return Some(value);
    }
    if let Some(value) = value.as_str() {
        return match value.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            _ => None,
        };
    }
    match value.as_f64() {
        Some(0.0) => Some(false),
        Some(1.0) => Some(true),
        _ => None,
    }
}

impl Field {
    fn normalize(
        &self,
        value: &Value,
        location: &[Value],
        errors: &mut Vec<Value>,
    ) -> Option<Value> {
        if value.is_null() && !matches!(self, Self::RequiredString | Self::Bool { nullable: false })
        {
            return Some(Value::Null);
        }
        let (kind, message) = match self {
            Self::String | Self::RequiredString if value.is_string() => return Some(value.clone()),
            Self::String | Self::RequiredString => {
                ("string_type", "Input should be a valid string")
            }
            Self::Bool { .. } => {
                if let Some(parsed) = bool_value(value) {
                    return Some(json!(parsed));
                }
                if value.is_string() || value.is_number() {
                    (
                        "bool_parsing",
                        "Input should be a valid boolean, unable to interpret input",
                    )
                } else {
                    ("bool_type", "Input should be a valid boolean")
                }
            }
            Self::Number => {
                let parsed = value
                    .as_f64()
                    .or_else(|| {
                        value
                            .as_str()
                            .and_then(|value| value.trim().parse::<f64>().ok())
                    })
                    .or_else(|| value.as_bool().map(|flag| f64::from(u8::from(flag))));
                if let Some(value) = parsed.filter(|value| value.is_finite()) {
                    return Some(json!(value));
                }
                if value.is_string() {
                    (
                        "float_parsing",
                        "Input should be a valid number, unable to parse string as a number",
                    )
                } else {
                    ("float_type", "Input should be a valid number")
                }
            }
            Self::Choices(choices, expected) => {
                if value.as_str().is_some_and(|value| choices.contains(&value)) {
                    return Some(value.clone());
                }
                let mut error = invalid(
                    "literal_error",
                    location,
                    &format!("Input should be {expected}"),
                    value,
                );
                error["ctx"] = json!({"expected": expected});
                errors.push(error);
                return None;
            }
            Self::StringList => {
                if let Some(items) = value.as_array() {
                    for (index, item) in items
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| !item.is_string())
                    {
                        let mut location = location.to_vec();
                        location.push(json!(index));
                        errors.push(invalid(
                            "string_type",
                            &location,
                            "Input should be a valid string",
                            item,
                        ));
                    }
                    return Some(value.clone());
                }
                ("list_type", "Input should be a valid list")
            }
            Self::Effort => {
                let effort = value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string());
                let effort = effort.trim().to_lowercase();
                return Some(if effort.is_empty() {
                    Value::Null
                } else {
                    json!(effort)
                });
            }
        };
        errors.push(invalid(kind, location, message, value));
        None
    }
}

fn parse(
    value: &Value,
    location: &[Value],
    errors: &mut Vec<Value>,
) -> Result<Option<Input>, Failure> {
    let Some(object) = value.as_object() else {
        errors.push(invalid(
            "model_attributes_type",
            location,
            "Input should be a valid dictionary or object to extract fields from",
            value,
        ));
        return Ok(None);
    };
    let previous = errors.len();
    let mut normalized = Map::new();
    normalized.insert("prompt".into(), json!(""));
    for (key, field) in FIELDS {
        let mut location = location.to_vec();
        location.push(json!(key));
        if let Some(input) = object.get(*key) {
            let output_key = if *key == "agent_name" { "agent" } else { key };
            if let Some(output) = field.normalize(input, &location, errors)
                && (*key != "prompt" || !output.is_null())
            {
                normalized.insert(output_key.to_string(), output);
            }
        } else if *key == "task_id" {
            errors.push(invalid("missing", &location, "Field required", value));
        }
    }
    for (key, input) in object {
        if !FIELDS.iter().any(|(field, _)| key == field) {
            let mut location = location.to_vec();
            location.push(json!(key));
            errors.push(invalid(
                "extra_forbidden",
                &location,
                "Extra inputs are not permitted",
                input,
            ));
        }
    }
    if errors.len() != previous {
        return Ok(None);
    }
    let web_chat = normalized
        .remove("web_chat")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let args: SpawnArgs =
        serde_json::from_value(Value::Object(normalized)).map_err(|_| Failure::internal())?;
    let task_ref = args.task_id.clone().ok_or_else(Failure::internal)?;
    Ok(Some(Input {
        task_ref,
        web_chat,
        args,
    }))
}

pub(super) fn single(value: &Value) -> Result<Input, Failure> {
    let mut errors = Vec::new();
    parse(value, &[json!("body")], &mut errors)?.ok_or_else(|| Failure::validation(errors))
}

pub(super) fn batch(value: &Value) -> Result<Vec<Input>, Failure> {
    let Some(object) = value.as_object() else {
        return Err(Failure::validation(vec![invalid(
            "model_attributes_type",
            &[json!("body")],
            "Input should be a valid dictionary or object to extract fields from",
            value,
        )]));
    };
    let location = [json!("body"), json!("spawns")];
    let Some(spawns) = object.get("spawns") else {
        return Err(Failure::validation(vec![invalid(
            "missing",
            &location,
            "Field required",
            value,
        )]));
    };
    let Some(spawns) = spawns.as_array() else {
        return Err(Failure::validation(vec![invalid(
            "list_type",
            &location,
            "Input should be a valid list",
            spawns,
        )]));
    };
    let mut errors = Vec::new();
    let mut parsed = Vec::with_capacity(spawns.len().min(20));
    for (index, spawn) in spawns.iter().enumerate() {
        if let Some(item) = parse(
            spawn,
            &[json!("body"), json!("spawns"), json!(index)],
            &mut errors,
        )? && parsed.len() < 20
        {
            parsed.push(item);
        }
    }
    if !errors.is_empty() {
        return Err(Failure::validation(errors));
    }
    match spawns.len() {
        0 => Err(Failure::bad("No spawn requests provided")),
        21.. => Err(Failure::bad("Maximum 20 spawns per batch")),
        _ => Ok(parsed),
    }
}
