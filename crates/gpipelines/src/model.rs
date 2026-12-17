//! Pipeline definition normalization.

use std::collections::BTreeSet;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::json::Json;
use gobby_runtime::pystr;
use gobby_templates::decode_definition_yaml;
use serde_json::{Map, Value, json};

type Fields = Map<String, Value>;

const EXECUTION_FIELDS: [&str; 5] = ["exec", "prompt", "invoke_pipeline", "mcp", "wait"];

/// Decode a YAML definition and normalize its model fields.
pub fn parse_yaml(text: &str) -> Result<Value, DomainError> {
    normalize(decode_definition_yaml(text).map_err(invalid)?)
}

/// Validate the model and return its normalized JSON form, with defaults applied.
pub fn normalize(value: Value) -> Result<Value, DomainError> {
    let input = object(value, "Pipeline definition")?;
    let mut model = json!({
        "name": null,
        "description": null,
        "version": "1.0",
        "type": "pipeline",
        "enabled": true,
        "priority": 100,
        "deprecated": false,
        "deprecated_reason": null,
        "tags": [],
        "inputs": {},
        "outputs": {},
        "strict_inputs": false,
        "steps": [],
        "webhooks": null,
        "expose_as_tool": false,
        "resume_on_restart": false,
        "operator_messaging": false,
    });
    overlay(&mut model, input);
    require_text(&model["name"], "name")?;
    optional_text(&model["description"], "description")?;
    optional_text(&model["deprecated_reason"], "deprecated_reason")?;
    if model["type"] != "pipeline" {
        return Err(invalid("Pipeline definition type must be pipeline"));
    }
    model["version"] = if model["version"].is_null() {
        json!("1.0")
    } else {
        json!(pystr::str_of(&Json::from(&model["version"])))
    };
    for field in [
        "enabled",
        "deprecated",
        "strict_inputs",
        "expose_as_tool",
        "resume_on_restart",
        "operator_messaging",
    ] {
        model[field] = json!(boolean(&model[field], field)?);
    }
    model["priority"] = integer(&model["priority"], "priority")?;
    for field in ["inputs", "outputs"] {
        if !model[field].is_object() {
            return Err(invalid(format!("{field} must be an object")));
        }
    }
    text_list(&model["tags"], "tags")?;
    if model["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|tag| pystr::strip(tag).is_empty())
    {
        return Err(invalid("Pipeline tags must be non-empty strings"));
    }
    if !model["webhooks"].is_null() {
        model["webhooks"] = webhooks(model["webhooks"].take())?;
    }
    let Value::Array(steps) = model["steps"].take() else {
        return Err(invalid("Pipeline steps must be a list"));
    };
    let steps: Vec<_> = steps
        .into_iter()
        .map(normalize_step)
        .collect::<Result<_, _>>()?;
    let mut ids = BTreeSet::new();
    for step in &steps {
        let id = require_text(&step["id"], "step id")?;
        if !ids.insert(id) {
            return Err(invalid(format!(
                "Pipeline step IDs must be unique. Duplicate: {id}"
            )));
        }
    }
    if steps.is_empty() && model["deprecated"] != true {
        return Err(invalid("Pipeline requires at least one step"));
    }
    model["steps"] = Value::Array(steps);
    Ok(model)
}

fn normalize_step(value: Value) -> Result<Value, DomainError> {
    let input = object(value, "Pipeline step")?;
    if input.contains_key("activate_workflow") {
        return Err(invalid(
            "activate_workflow is not a supported pipeline step type",
        ));
    }
    let mut step = json!({
        "id": null,
        "exec": null,
        "prompt": null,
        "invoke_pipeline": null,
        "mcp": null,
        "wait": null,
        "condition": null,
        "approval": null,
        "tools": [],
        "input": null,
        "timeout_seconds": null,
    });
    overlay(&mut step, input);
    require_text(&step["id"], "step id")?;
    for field in ["exec", "prompt", "condition", "input"] {
        optional_text(&step[field], field)?;
    }
    text_list(&step["tools"], "tools")?;
    for field in ["invoke_pipeline", "wait"] {
        let value = &step[field];
        if !(value.is_null()
            || value.is_object()
            || field == "invoke_pipeline" && value.is_string())
        {
            return Err(invalid(format!("Invalid {field} step")));
        }
    }
    if !step["mcp"].is_null() {
        step["mcp"] = mcp(step["mcp"].take())?;
    }
    if !step["approval"].is_null() {
        step["approval"] = approval(step["approval"].take())?;
    }
    step["timeout_seconds"] = timeout(step["timeout_seconds"].take())?;
    match EXECUTION_FIELDS
        .iter()
        .filter(|field| !step[**field].is_null())
        .count()
    {
        1 => Ok(step),
        0 => Err(invalid(
            "PipelineStep requires at least one execution type: exec, prompt, invoke_pipeline, mcp, or wait",
        )),
        _ => Err(invalid(
            "PipelineStep exec, prompt, invoke_pipeline, mcp, and wait are mutually exclusive - only one allowed",
        )),
    }
}

fn timeout(value: Value) -> Result<Value, DomainError> {
    if value.is_null() {
        return Ok(value);
    }
    if let Some(number) = value.as_f64() {
        return if number.is_finite() && number > 0.0 {
            Ok(json!(number))
        } else {
            Err(invalid("timeout_seconds must be greater than 0"))
        };
    }
    if let Some(text) = value.as_str()
        && let Some(expression) = pystr::strip(text)
            .strip_prefix("${{")
            .and_then(|text| text.strip_suffix("}}"))
        && !pystr::strip(expression).is_empty()
    {
        return Ok(value);
    }
    Err(invalid(
        "timeout_seconds must be a positive number or template expression",
    ))
}

pub(crate) fn mcp(value: Value) -> Result<Value, DomainError> {
    let mut model = json!({"server": null, "tool": null, "arguments": null, "on_refused": "fail"});
    overlay(&mut model, object(value, "mcp")?);
    require_text(&model["server"], "mcp.server")?;
    require_text(&model["tool"], "mcp.tool")?;
    if !model["arguments"].is_null() && !model["arguments"].is_object() {
        return Err(invalid("mcp.arguments must be an object"));
    }
    if !matches!(model["on_refused"].as_str(), Some("fail" | "record")) {
        return Err(invalid("mcp.on_refused must be fail or record"));
    }
    Ok(model)
}

fn approval(value: Value) -> Result<Value, DomainError> {
    let mut model = json!({"required": false, "message": null, "timeout_seconds": null});
    overlay(&mut model, object(value, "approval")?);
    model["required"] = json!(boolean(&model["required"], "approval.required")?);
    optional_text(&model["message"], "approval.message")?;
    if !model["timeout_seconds"].is_null() {
        model["timeout_seconds"] = integer(&model["timeout_seconds"], "approval.timeout_seconds")?;
    }
    Ok(model)
}

fn webhooks(value: Value) -> Result<Value, DomainError> {
    let mut model = json!({"on_approval_pending": null, "on_complete": null, "on_failure": null});
    overlay(&mut model, object(value, "webhooks")?);
    for event in ["on_approval_pending", "on_complete", "on_failure"] {
        let value = model[event].take();
        if !value.is_null() {
            let mut endpoint = json!({"url": null, "method": "POST", "headers": {}});
            overlay(&mut endpoint, object(value, event)?);
            require_text(&endpoint["url"], "webhook url")?;
            require_text(&endpoint["method"], "webhook method")?;
            if !endpoint["headers"]
                .as_object()
                .is_some_and(|headers| headers.values().all(Value::is_string))
            {
                return Err(invalid("Webhook headers must be an object of strings"));
            }
            model[event] = endpoint;
        }
    }
    Ok(model)
}

fn object(value: Value, field: &str) -> Result<Fields, DomainError> {
    match value {
        Value::Object(fields) => Ok(fields),
        _ => Err(invalid(format!("{field} must be an object"))),
    }
}

fn overlay(model: &mut Value, input: Fields) {
    if let Some(fields) = model.as_object_mut() {
        for (key, value) in input {
            if let Some(field) = fields.get_mut(&key) {
                *field = value;
            }
        }
    }
}

fn boolean(value: &Value, field: &str) -> Result<bool, DomainError> {
    match value {
        Value::Bool(value) => return Ok(*value),
        Value::Number(number) if number.as_f64() == Some(0.0) => return Ok(false),
        Value::Number(number) if number.as_f64() == Some(1.0) => return Ok(true),
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => return Ok(true),
            "0" | "off" | "f" | "false" | "n" | "no" => return Ok(false),
            _ => {}
        },
        _ => {}
    }
    Err(invalid(format!("{field} must be a valid boolean")))
}

fn integer(value: &Value, field: &str) -> Result<Value, DomainError> {
    if value.is_i64() || value.is_u64() {
        return Ok(value.clone());
    }
    if let Some(value) = value.as_bool() {
        return Ok(json!(i64::from(value)));
    }
    if let Some(text) = value.as_str() {
        let text = pystr::strip(text);
        let whole = match text.split_once('.') {
            Some((whole, fraction)) if fraction.bytes().all(|digit| digit == b'0') => whole,
            _ => text,
        };
        if let Ok(number) = whole.parse::<i64>() {
            return Ok(json!(number));
        }
        if let Ok(number) = whole.parse::<u64>() {
            return Ok(json!(number));
        }
    }
    if let Some(number) = value.as_f64()
        && number.fract() == 0.0
    {
        if number >= i64::MIN as f64 && number < i64::MAX as f64 {
            return Ok(json!(number as i64));
        }
        if number >= 0.0 && number < u64::MAX as f64 {
            return Ok(json!(number as u64));
        }
    }
    Err(invalid(format!("{field} must be a valid integer")))
}

fn require_text<'a>(value: &'a Value, field: &str) -> Result<&'a str, DomainError> {
    value
        .as_str()
        .ok_or_else(|| invalid(format!("{field} must be a string")))
}

fn optional_text(value: &Value, field: &str) -> Result<(), DomainError> {
    if !value.is_null() {
        require_text(value, field)?;
    }
    Ok(())
}

fn text_list(value: &Value, field: &str) -> Result<(), DomainError> {
    if value
        .as_array()
        .is_some_and(|values| values.iter().all(Value::is_string))
    {
        Ok(())
    } else {
        Err(invalid(format!("{field} must be a list of strings")))
    }
}

pub(crate) fn invalid(message: impl Into<String>) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}
