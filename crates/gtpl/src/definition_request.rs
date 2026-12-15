//! The write routes' requests, read as FastAPI reads `CreateAgentDefinitionRequest` and
//! `UpdateAgentDefinitionRequest` (`agent_definition_requests.py:39-129`) and the three PATCH
//! models (`agents.py:476-494`). A body that is not JSON, a legacy key and a
//! mistyped, missing or unknown field answer 422 with pydantic's errors, declared fields
//! first and unknown keys after them. The values the model converts come back converted.

use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, Response, StatusCode};
use serde_json::{Map, Value, json};

use crate::agent_model::python::{lax_bool, lax_float, strip};
use crate::definition_reads::json_answer;
use crate::python_json;
use crate::sync::python_value::value_repr;

/// The largest body a route reads, axum's default limit.
const BODY_LIMIT: usize = 2 * 1024 * 1024;

/// What the request model accepts in a field.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// `reasoning_effort`, which the models pass through `str()`.
    Any,
    Text,
    Texts,
    Flag,
    Number,
    Dict,
    Prompts,
    Fallbacks,
}

/// A request model's fields in declaration order, and whether each accepts null.
type Fields = &'static [(&'static str, Kind, bool)];

/// A route's request model.
pub(crate) struct Request {
    fields: Fields,
    /// The one field a body must carry.
    required: Option<&'static str>,
    /// Whether retired and undeclared keys are refused, or else ignored.
    strict: bool,
}

/// `CreateAgentDefinitionRequest`.
pub(crate) const CREATE: Request = Request {
    fields: CREATE_FIELDS,
    required: Some("name"),
    strict: true,
};

/// `UpdateAgentDefinitionRequest`.
pub(crate) const UPDATE: Request = Request {
    fields: UPDATE_FIELDS,
    required: None,
    strict: true,
};

/// `PatchRulesRequest`.
pub(crate) const RULES: Request =
    patch(&[("add", Kind::Texts, true), ("remove", Kind::Texts, true)]);

/// `PatchRuleSelectorsRequest`.
pub(crate) const RULE_SELECTORS: Request = patch(&[
    ("add_include", Kind::Texts, true),
    ("remove_include", Kind::Texts, true),
    ("add_exclude", Kind::Texts, true),
    ("remove_exclude", Kind::Texts, true),
]);

/// `PatchVariablesRequest`.
pub(crate) const VARIABLES: Request =
    patch(&[("set", Kind::Dict, true), ("remove", Kind::Texts, true)]);

const fn patch(fields: Fields) -> Request {
    Request {
        fields,
        required: None,
        strict: false,
    }
}

const UPDATE_FIELDS: Fields = &[
    ("name", Kind::Text, true),
    ("description", Kind::Text, true),
    ("version", Kind::Text, true),
    ("sources", Kind::Texts, true),
    ("surfaces", Kind::Texts, true),
    ("prompts", Kind::Prompts, true),
    ("provider", Kind::Text, true),
    ("model", Kind::Text, true),
    ("reasoning_effort", Kind::Any, true),
    ("reasoning_required", Kind::Flag, true),
    ("fallback_agent", Kind::Text, true),
    ("fallbacks", Kind::Fallbacks, true),
    ("checkout_mode", Kind::Text, true),
    ("base_branch", Kind::Text, true),
    ("timeout", Kind::Number, true),
    ("prewarm_pre_commit_store", Kind::Flag, true),
    ("workflows", Kind::Dict, true),
    ("step_workflow", Kind::Dict, true),
    ("enabled", Kind::Flag, true),
    ("blocked_tools", Kind::Texts, true),
    ("blocked_mcp_tools", Kind::Texts, true),
    ("implementation_domains", Kind::Texts, true),
    ("task_categories", Kind::Texts, true),
    ("tags", Kind::Texts, true),
];

const CREATE_FIELDS: Fields = &[
    ("name", Kind::Text, false),
    ("project_id", Kind::Text, true),
    ("description", Kind::Text, true),
    ("version", Kind::Text, true),
    ("sources", Kind::Texts, true),
    ("surfaces", Kind::Texts, true),
    ("prompts", Kind::Prompts, false),
    ("provider", Kind::Text, false),
    ("model", Kind::Text, true),
    ("reasoning_effort", Kind::Any, true),
    ("reasoning_required", Kind::Flag, true),
    ("fallback_agent", Kind::Text, true),
    ("fallbacks", Kind::Fallbacks, true),
    ("checkout_mode", Kind::Text, true),
    ("base_branch", Kind::Text, false),
    ("timeout", Kind::Number, false),
    ("prewarm_pre_commit_store", Kind::Flag, false),
    ("workflows", Kind::Dict, true),
    ("blocked_tools", Kind::Texts, true),
    ("blocked_mcp_tools", Kind::Texts, true),
    ("implementation_domains", Kind::Texts, true),
    ("task_categories", Kind::Texts, true),
    ("enabled", Kind::Flag, false),
    ("tags", Kind::Texts, true),
    ("step_workflow", Kind::Dict, true),
];

/// `_LEGACY_STEP_KEYS` (`agent_definition_requests.py:14-18`).
const LEGACY_STEP_KEYS: [(&str, &str); 3] = [
    ("steps", "step_workflow.steps"),
    ("step_variables", "step_workflow.variables"),
    ("exit_condition", "step_workflow.exit_condition"),
];

/// The retired prompt fields (`agent_definition_requests.py:25-27`).
const LEGACY_PROMPTS: [&str; 4] = ["role", "goal", "personality", "instructions"];

/// A route's early answer, boxed so each `Result` stays small.
pub(crate) type Refusal = Box<Response<Body>>;

/// The request's fields, checked and converted.
pub(crate) async fn read(
    request: &Request,
    headers: &HeaderMap,
    body: Body,
) -> Result<Map<String, Value>, Refusal> {
    let bytes = to_bytes(body, BODY_LIMIT).await.map_err(|_| unreadable())?;
    let raw = if bytes.is_empty() {
        Value::Null
    } else if json_body(headers) {
        let text = std::str::from_utf8(&bytes).map_err(|_| unreadable())?;
        serde_json::from_str(text).map_err(|_| invalid_json(text))?
    } else {
        Value::String(String::from_utf8_lossy(&bytes).into_owned())
    };
    let mut fields = match raw {
        Value::Object(fields) => fields,
        Value::Null => {
            let error = issue("missing", json!(["body"]), "Field required", &Value::Null);
            return Err(unprocessable(vec![error]));
        }
        other => return Err(unprocessable(vec![not_an_object(json!(["body"]), &other)])),
    };
    if request.strict
        && let Some(message) = legacy(&fields)
    {
        let message = format!("Value error, {message}");
        let input = Value::Object(fields);
        let mut error = issue("value_error", json!(["body"]), &message, &input);
        error["ctx"] = json!({"error": {}});
        return Err(unprocessable(vec![error]));
    }
    let errors = errors(request, &fields);
    if !errors.is_empty() {
        return Err(unprocessable(errors));
    }
    convert(request, &mut fields);
    Ok(fields)
}

/// The values the body model would refuse, or store unlike the request model.
fn convert(request: &Request, fields: &mut Map<String, Value>) {
    for (field, kind, _) in request.fields {
        if *kind == Kind::Flag
            && let Some(value) = fields.get_mut(*field)
            && let Ok(flag) = lax_bool(value)
        {
            *value = Value::Bool(flag);
        }
    }
    if let Some(effort) = fields.get_mut("reasoning_effort")
        && !effort.is_null()
    {
        // `normalize_reasoning_effort(str(value))` (`agents/reasoning.py:45-52`).
        let text = match &*effort {
            Value::String(text) => text.clone(),
            other => value_repr(other),
        };
        let normalized = strip(&text).to_lowercase();
        *effort = if normalized.is_empty() {
            Value::Null
        } else {
            Value::String(normalized)
        };
    }
}

fn errors(request: &Request, fields: &Map<String, Value>) -> Vec<Value> {
    let body = [json!("body")];
    let mut errors = Vec::new();
    for (field, kind, nullable) in request.fields {
        match fields.get(*field) {
            None if request.required == Some(*field) => errors.push(missing(fields, &body, field)),
            None => {}
            Some(Value::Null) if *nullable => {}
            Some(value) => check(*kind, value, &under(&body, *field), &mut errors),
        }
    }
    if request.strict {
        unknown(
            fields,
            |key| request.fields.iter().any(|(field, ..)| *field == key),
            &body,
            &mut errors,
        );
    }
    errors
}

fn check(kind: Kind, value: &Value, at: &[Value], errors: &mut Vec<Value>) {
    match kind {
        Kind::Any => {}
        Kind::Text => text(value, at, errors),
        Kind::Texts => each(value, at, errors, text),
        Kind::Flag => scalar("bool", lax_bool(value).err(), value, at, errors),
        Kind::Number => scalar("float", lax_float(value).err(), value, at, errors),
        Kind::Dict if value.is_object() => {}
        Kind::Dict => {
            let message = "Input should be a valid dictionary";
            errors.push(issue("dict_type", json!(at), message, value));
        }
        Kind::Prompts => prompts(value, at, errors),
        Kind::Fallbacks => each(value, at, errors, fallback),
    }
}

fn text(value: &Value, at: &[Value], errors: &mut Vec<Value>) {
    if !value.is_string() {
        let message = "Input should be a valid string";
        errors.push(issue("string_type", json!(at), message, value));
    }
}

/// A list, each item checked by `item`.
fn each(
    value: &Value,
    at: &[Value],
    errors: &mut Vec<Value>,
    item: fn(&Value, &[Value], &mut Vec<Value>),
) {
    match value {
        Value::Array(items) => {
            for (index, value) in items.iter().enumerate() {
                item(value, &under(at, index), errors);
            }
        }
        _ => errors.push(issue(
            "list_type",
            json!(at),
            "Input should be a valid list",
            value,
        )),
    }
}

/// A lax conversion's error: `<name>_parsing` for a value of a readable type that does not
/// convert, else `<name>_type`.
fn scalar(
    name: &str,
    failure: Option<String>,
    value: &Value,
    at: &[Value],
    errors: &mut Vec<Value>,
) {
    if let Some(message) = failure {
        let suffix = if message.contains(", unable to ") {
            "parsing"
        } else {
            "type"
        };
        let kind = format!("{name}_{suffix}");
        errors.push(issue(&kind, json!(at), &message, value));
    }
}

/// `AgentPromptBlocks` (`agent_models.py:101-115`).
fn prompts(value: &Value, at: &[Value], errors: &mut Vec<Value>) {
    const BLOCKS: [&str; 2] = ["persona", "agent"];
    let Value::Object(fields) = value else {
        errors.push(not_an_object(json!(at), value));
        return;
    };
    for block in BLOCKS {
        match fields.get(block) {
            None | Some(Value::Null) => {}
            Some(Value::String(prompt)) if strip(prompt).is_empty() => {
                let mut error = issue(
                    "value_error",
                    json!(under(at, block)),
                    "Value error, prompt blocks must be non-empty strings",
                    &fields[block],
                );
                error["ctx"] = json!({"error": {}});
                errors.push(error);
            }
            Some(value) => text(value, &under(at, block), errors),
        }
    }
    unknown(fields, |key| BLOCKS.contains(&key), at, errors);
}

/// `AgentModelFallback` (`agent_models.py:126-136`).
fn fallback(value: &Value, at: &[Value], errors: &mut Vec<Value>) {
    const PARTS: [(&str, bool); 3] = [
        ("provider", true),
        ("model", true),
        ("reasoning_effort", false),
    ];
    let Value::Object(fields) = value else {
        errors.push(not_an_object(json!(at), value));
        return;
    };
    for (part, required) in PARTS {
        match fields.get(part) {
            None if required => errors.push(missing(fields, at, part)),
            None => {}
            Some(Value::Null) if !required => {}
            Some(Value::String(text)) if text.is_empty() => {
                let mut error = issue(
                    "string_too_short",
                    json!(under(at, part)),
                    "String should have at least 1 character",
                    &fields[part],
                );
                error["ctx"] = json!({"min_length": 1});
                errors.push(error);
            }
            Some(value) => text(value, &under(at, part), errors),
        }
    }
    unknown(
        fields,
        |key| PARTS.iter().any(|(part, _)| *part == key),
        at,
        errors,
    );
}

/// One error for each key a model with `extra="forbid"` does not declare.
fn unknown(
    fields: &Map<String, Value>,
    declared: impl Fn(&str) -> bool,
    at: &[Value],
    errors: &mut Vec<Value>,
) {
    for (key, value) in fields {
        if !declared(key) {
            errors.push(issue(
                "extra_forbidden",
                json!(under(at, key.as_str())),
                "Extra inputs are not permitted",
                value,
            ));
        }
    }
}

fn missing(fields: &Map<String, Value>, at: &[Value], field: &str) -> Value {
    issue(
        "missing",
        json!(under(at, field)),
        "Field required",
        &Value::Object(fields.clone()),
    )
}

fn not_an_object(location: Value, input: &Value) -> Value {
    issue(
        "model_attributes_type",
        location,
        "Input should be a valid dictionary or object to extract fields from",
        input,
    )
}

/// The location of `part` inside `at`.
fn under(at: &[Value], part: impl Into<Value>) -> Vec<Value> {
    let mut location = at.to_vec();
    location.push(part.into());
    location
}

/// One pydantic error as FastAPI answers it.
fn issue(kind: &str, location: Value, message: &str, input: &Value) -> Value {
    json!({"type": kind, "loc": location, "msg": message, "input": input})
}

/// FastAPI reads a body as JSON with no content type or an `application/json` or
/// `application/*+json` one.
fn json_body(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(CONTENT_TYPE) else {
        return true;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    if value.is_empty() {
        return true;
    }
    let media = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match media.split_once('/') {
        Some(("application", subtype)) => subtype == "json" || subtype.ends_with("+json"),
        _ => false,
    }
}

/// `_reject_legacy_step_keys` (`agent_definition_requests.py:21-36`).
fn legacy(fields: &Map<String, Value>) -> Option<String> {
    for (key, hint) in LEGACY_STEP_KEYS {
        if fields.contains_key(key) {
            return Some(format!("Use {hint} instead of top-level {key}"));
        }
    }
    let named: Vec<&str> = LEGACY_PROMPTS
        .into_iter()
        .filter(|key| fields.contains_key(*key))
        .collect();
    (!named.is_empty()).then(|| {
        format!(
            "Legacy prompt fields are no longer accepted: {}. Use prompts.persona for \
             interactive guidance and prompts.agent for spawned-run instructions.",
            named.join(", ")
        )
    })
}

/// FastAPI's 422 for a body that is not JSON. A text only Python reads, such as one holding
/// `NaN`, answers as an unreadable body.
fn invalid_json(text: &str) -> Refusal {
    python_json::decode_error(text).map_or_else(unreadable, |error| {
        unprocessable(vec![json!({
            "type": "json_invalid", "loc": ["body", error.position], "msg": "JSON decode error",
            "input": {}, "ctx": {"error": error.message},
        })])
    })
}

/// FastAPI's answer to a body it could not read.
fn unreadable() -> Refusal {
    Box::new(json_answer(
        StatusCode::BAD_REQUEST,
        &json!({"detail": "There was an error parsing the body"}),
    ))
}

fn unprocessable(errors: Vec<Value>) -> Refusal {
    Box::new(json_answer(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": errors}),
    ))
}
