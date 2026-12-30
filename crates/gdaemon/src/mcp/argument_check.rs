//! Python's pre-dispatch argument check of a `call_tool` (tool_execution.py:499-543): the
//! caller's session and project fill the required `session_id` and `project_id` the
//! arguments lack, Python's type-only checker reads the arguments
//! (argument_validation.py:168-199), and a refusal answers Python's schema guidance
//! (schema_guidance.py:68-96) before anything is dispatched or recorded. Every call is
//! checked: Python skips a tool whose input schema is empty (`if input_schema:`,
//! tool_execution.py:547-549), and that skip is not ported (ruling 32).

use serde_json::{Map, Value, json};

use super::py_text::{equal, repr, str_repr};

/// Fills a `session_id` or `project_id` that `schema` lists as required and `arguments`
/// lack with the caller's, when the caller has one (tool_execution.py:133-164).
pub(super) fn inject(
    arguments: &mut Map<String, Value>,
    schema: &Value,
    session_id: Option<&str>,
    project_id: Option<&str>,
) {
    let required = |name: &str| {
        schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| required.iter().any(|item| item.as_str() == Some(name)))
    };
    for (name, value) in [("session_id", session_id), ("project_id", project_id)] {
        if let Some(value) = value.filter(|value| !value.is_empty())
            && !arguments.contains_key(name)
            && required(name)
        {
            arguments.insert(name.to_owned(), Value::String(value.to_owned()));
        }
    }
}

/// Python's `check_arguments`: one error per argument outside the schema's `properties`
/// or failing its property's type or enum, in argument order, then one per missing
/// required property, in the schema's order. Every key outside `properties` is refused,
/// whatever the schema's `additionalProperties` says, as Python's checker ignores it; a
/// tool that wants free-form keys nests them under a named property.
pub(super) fn check(arguments: &Map<String, Value>, schema: &Value) -> Vec<String> {
    let empty = Map::new();
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut errors = Vec::new();
    for (key, value) in arguments {
        let Some(property) = properties.get(key) else {
            let similar = properties
                .keys()
                .find(|name| key.contains(name.as_str()) || name.contains(key.as_str()));
            errors.push(match similar {
                Some(name) => format!("Unknown parameter '{key}'. Did you mean '{name}'?"),
                None => {
                    let names: Vec<String> = properties.keys().map(|name| str_repr(name)).collect();
                    format!(
                        "Unknown parameter '{key}'. Valid parameters: [{}]",
                        names.join(", ")
                    )
                }
            });
            continue;
        };
        let verdict = evaluate(value, property);
        if verdict.matched != Some(false) {
            continue;
        }
        if let Some(allowed) = verdict.allowed.filter(|allowed| !allowed.is_empty()) {
            let shown: Vec<String> = allowed.iter().map(repr).collect();
            errors.push(format!(
                "Invalid value for parameter '{key}': expected one of {}",
                shown.join(", ")
            ));
        } else if !verdict.types.is_empty() {
            errors.push(format!(
                "Invalid type for parameter '{key}': expected {}, got {}",
                verdict.types.join(" or "),
                type_name(value)
            ));
        }
    }
    let required = schema.get("required").and_then(Value::as_array);
    for name in required.into_iter().flatten().filter_map(Value::as_str) {
        if !arguments.contains_key(name) {
            errors.push(format!("Missing required parameter '{name}'"));
        }
    }
    errors
}

/// Python's pre-validation answer for `errors` (schema_guidance.py:82-96): the error
/// `Invalid arguments: <errors as Python's list repr>`, the errors, the default hint and
/// the input schema.
pub(super) fn refusal(server: &str, tool: &str, errors: Vec<String>, schema: &Value) -> Value {
    let listed: Vec<String> = errors.iter().map(|error| str_repr(error)).collect();
    refusal_with_message(
        server,
        tool,
        format!("Invalid arguments: [{}]", listed.join(", ")),
        errors,
        Some(schema),
    )
}

pub(super) fn refusal_with_message(
    server: &str,
    tool: &str,
    message: String,
    errors: Vec<String>,
    schema: Option<&Value>,
) -> Value {
    let mut reply = json!({
        "success": false,
        "error": message,
        "error_code": "INVALID_ARGUMENTS",
        "validation_errors": errors,
        "server_name": server,
        "tool_name": tool,
        "hint": "Review the schema for the accepted arguments.",
    });
    if let Some(schema) = schema {
        reply["schema"] = schema.clone();
    }
    reply
}

/// What Python's `_evaluate_type_schema` makes of a value against one property schema:
/// whether it matches (`None` when the checker cannot tell), the types the schema names,
/// and the enum values it allows when the value is outside one.
struct Verdict {
    matched: Option<bool>,
    types: Vec<String>,
    allowed: Option<Vec<Value>>,
}

/// Python's `_evaluate_type_schema` (argument_validation.py:82-146).
fn evaluate(value: &Value, schema: &Value) -> Verdict {
    let Some(schema) = schema.as_object() else {
        return Verdict {
            matched: None,
            types: Vec::new(),
            allowed: None,
        };
    };
    let mut checks: Vec<Option<bool>> = Vec::new();
    let mut types: Vec<String> = Vec::new();
    let mut allowed: Vec<Value> = Vec::new();
    if let Some(declaration) = schema.get("type") {
        let (matched, declared) = declared_types(value, declaration);
        checks.push(matched);
        types.extend(declared);
    }
    match schema.get("enum") {
        Some(Value::Array(items)) => {
            let contained = enum_contains(value, items);
            checks.push(Some(contained));
            if !contained {
                for item in items {
                    add_value(&mut allowed, item);
                }
            }
        }
        Some(_) => checks.push(None),
        None => {}
    }
    match schema.get("anyOf") {
        Some(Value::Array(branches)) if !branches.is_empty() => {
            let mut branch_checks = Vec::new();
            for branch in branches {
                let verdict = evaluate(value, branch);
                for name in verdict.types {
                    if !types.contains(&name) {
                        types.push(name);
                    }
                }
                if verdict.matched == Some(false) {
                    for item in verdict.allowed.iter().flatten() {
                        add_value(&mut allowed, item);
                    }
                }
                branch_checks.push(verdict.matched);
            }
            checks.push(if branch_checks.contains(&Some(true)) {
                Some(true)
            } else if branch_checks.contains(&None) {
                None
            } else {
                Some(false)
            });
        }
        Some(_) => checks.push(None),
        None => {}
    }
    let refused = checks.contains(&Some(false));
    Verdict {
        matched: if checks.is_empty() {
            None
        } else if refused {
            Some(false)
        } else if checks.iter().all(|check| *check == Some(true)) {
            Some(true)
        } else {
            None
        },
        types,
        allowed: refused.then_some(allowed),
    }
}

/// Appends `item` unless an equal value is already listed (Python's `not in`).
fn add_value(values: &mut Vec<Value>, item: &Value) {
    if !values.iter().any(|value| equal(value, item)) {
        values.push(item.clone());
    }
}

/// The JSON types the checker enforces.
const SUPPORTED: [&str; 7] = [
    "string", "number", "integer", "boolean", "object", "array", "null",
];

/// Python's `_evaluate_declared_types` (argument_validation.py:34-63) for a `type` keyword.
fn declared_types(value: &Value, declaration: &Value) -> (Option<bool>, Vec<String>) {
    match declaration {
        Value::String(name) if SUPPORTED.contains(&name.as_str()) => {
            (Some(matches_type(value, name)), vec![name.clone()])
        }
        Value::Array(items) => {
            let mut supported: Vec<String> = Vec::new();
            let mut unsupported = false;
            for item in items {
                match item.as_str().filter(|name| SUPPORTED.contains(name)) {
                    Some(name) if !supported.iter().any(|known| known == name) => {
                        supported.push(name.to_owned());
                    }
                    Some(_) => {}
                    None => unsupported = true,
                }
            }
            if supported.iter().any(|name| matches_type(value, name)) {
                (Some(true), supported)
            } else if unsupported || supported.is_empty() {
                (None, supported)
            } else {
                (Some(false), supported)
            }
        }
        _ => (None, Vec::new()),
    }
}

/// Python's `_matches_json_type` (argument_validation.py:13-31): a `bool` is no number,
/// and an integral float is an integer.
fn matches_type(value: &Value, name: &str) -> bool {
    match name {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64() || value.as_f64().is_some_and(integral),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "null" => value.is_null(),
        _ => false,
    }
}

fn integral(float: f64) -> bool {
    float.is_finite() && float.fract() == 0.0
}

/// Python's `_enum_contains` (argument_validation.py:66-79): a `bool` matches only the
/// same `bool`, and other values match by Python's `==`.
fn enum_contains(value: &Value, allowed: &[Value]) -> bool {
    allowed.iter().any(|item| match (value, item) {
        (Value::Bool(value), Value::Bool(item)) => value == item,
        (Value::Bool(_), _) | (_, Value::Bool(_)) => false,
        _ => equal(item, value),
    })
}

/// Python's `_json_type_name` (argument_validation.py:149-165).
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::String(_) => "string",
        Value::Object(_) => "object",
        Value::Array(_) => "array",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(number) if number.as_f64().is_some_and(integral) => "integer",
        Value::Number(_) => "number",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each row is a schema and arguments as JSON text, with Python's `check_arguments`
    /// list for them and the error its schema guidance gives that list. Every expected
    /// value is Python's own answer for the same JSON text (read-only probe of the
    /// worktree's Python).
    #[test]
    fn each_row_answers_pythons_errors_and_error_text() {
        let rows: [(&str, &str, &[&str], &str); 29] = [
            (
                r#"{"properties": {"n": {"type": "integer"}}}"#,
                r#"{"n": 1.0}"#,
                &[],
                "",
            ),
            (
                r#"{"properties": {"n": {"type": "integer"}}}"#,
                r#"{"n": 1.5}"#,
                &["Invalid type for parameter 'n': expected integer, got number"],
                r#"Invalid arguments: ["Invalid type for parameter 'n': expected integer, got number"]"#,
            ),
            (
                r#"{"properties": {"n": {"type": "string"}}}"#,
                r#"{"n": 2.0}"#,
                &["Invalid type for parameter 'n': expected string, got integer"],
                r#"Invalid arguments: ["Invalid type for parameter 'n': expected string, got integer"]"#,
            ),
            (
                r#"{"properties": {"n": {"type": "integer"}}}"#,
                r#"{"n": true}"#,
                &["Invalid type for parameter 'n': expected integer, got boolean"],
                r#"Invalid arguments: ["Invalid type for parameter 'n': expected integer, got boolean"]"#,
            ),
            (
                r#"{"properties": {"n": {"type": "number"}}}"#,
                r#"{"n": false}"#,
                &["Invalid type for parameter 'n': expected number, got boolean"],
                r#"Invalid arguments: ["Invalid type for parameter 'n': expected number, got boolean"]"#,
            ),
            (
                r#"{"properties": {"n": {"type": "string", "enum": ["a", "b"]}}}"#,
                r#"{"n": "c"}"#,
                &["Invalid value for parameter 'n': expected one of 'a', 'b'"],
                r#"Invalid arguments: ["Invalid value for parameter 'n': expected one of 'a', 'b'"]"#,
            ),
            (
                r#"{"properties": {"n": {"enum": [true]}}}"#,
                r#"{"n": 1}"#,
                &["Invalid value for parameter 'n': expected one of True"],
                r#"Invalid arguments: ["Invalid value for parameter 'n': expected one of True"]"#,
            ),
            (
                r#"{"properties": {"n": {"enum": [1, 1.0, true, "x"]}}}"#,
                r#"{"n": 2}"#,
                &["Invalid value for parameter 'n': expected one of 1, 'x'"],
                r#"Invalid arguments: ["Invalid value for parameter 'n': expected one of 1, 'x'"]"#,
            ),
            (
                r#"{"properties": {"n": {"enum": [[1]]}}}"#,
                r#"{"n": [true]}"#,
                &[],
                "",
            ),
            (
                r#"{"properties": {"n": {"enum": [0.5, 1e-07, 1e16, null, {"k": [1, "v"]}]}}}"#,
                r#"{"n": 3}"#,
                &[
                    "Invalid value for parameter 'n': expected one of 0.5, 1e-07, 1e+16, None, {'k': [1, 'v']}",
                ],
                r#"Invalid arguments: ["Invalid value for parameter 'n': expected one of 0.5, 1e-07, 1e+16, None, {'k': [1, 'v']}"]"#,
            ),
            (
                r#"{"properties": {"n": {"enum": []}}}"#,
                r#"{"n": 3}"#,
                &[],
                "",
            ),
            (
                r#"{"properties": {"n": {"enum": "x"}}}"#,
                r#"{"n": 3}"#,
                &[],
                "",
            ),
            (
                r#"{"properties": {"n": {"type": ["integer", "null"]}}}"#,
                r#"{"n": "s"}"#,
                &["Invalid type for parameter 'n': expected integer or null, got string"],
                r#"Invalid arguments: ["Invalid type for parameter 'n': expected integer or null, got string"]"#,
            ),
            (
                r#"{"properties": {"n": {"type": ["integer", "whatever"]}}}"#,
                r#"{"n": "s"}"#,
                &[],
                "",
            ),
            (
                r#"{"properties": {"n": {"type": "whatever"}}}"#,
                r#"{"n": "s"}"#,
                &[],
                "",
            ),
            (
                r#"{"properties": {"n": {"anyOf": [{"type": "integer"}, {"type": "string", "enum": ["a"]}]}}}"#,
                r#"{"n": 1.5}"#,
                &["Invalid value for parameter 'n': expected one of 'a'"],
                r#"Invalid arguments: ["Invalid value for parameter 'n': expected one of 'a'"]"#,
            ),
            (
                r#"{"properties": {"n": {"anyOf": [{"type": "integer"}, {"type": "string"}]}}}"#,
                r#"{"n": null}"#,
                &["Invalid type for parameter 'n': expected integer or string, got null"],
                r#"Invalid arguments: ["Invalid type for parameter 'n': expected integer or string, got null"]"#,
            ),
            (
                r#"{"properties": {"n": {"anyOf": [{"type": "integer"}, {}]}}}"#,
                r#"{"n": null}"#,
                &[],
                "",
            ),
            (
                r#"{"properties": {"n": {"anyOf": []}}}"#,
                r#"{"n": null}"#,
                &[],
                "",
            ),
            (
                r##"{"properties": {"n": {"$ref": "#/definitions/N"}}}"##,
                r#"{"n": "anything"}"#,
                &[],
                "",
            ),
            (
                r#"{"properties": {"name": {}, "names": {}}}"#,
                r#"{"nam": 1}"#,
                &["Unknown parameter 'nam'. Did you mean 'name'?"],
                r#"Invalid arguments: ["Unknown parameter 'nam'. Did you mean 'name'?"]"#,
            ),
            (
                r#"{"properties": {"name": {}}}"#,
                r#"{"first_name": 1}"#,
                &["Unknown parameter 'first_name'. Did you mean 'name'?"],
                r#"Invalid arguments: ["Unknown parameter 'first_name'. Did you mean 'name'?"]"#,
            ),
            (
                r#"{"properties": {}}"#,
                r#"{"it's": 1}"#,
                &["Unknown parameter 'it's'. Valid parameters: []"],
                r#"Invalid arguments: ["Unknown parameter 'it's'. Valid parameters: []"]"#,
            ),
            (
                r#"{"properties": {}}"#,
                r#"{"it's \"q\"": 1}"#,
                &["Unknown parameter 'it's \"q\"'. Valid parameters: []"],
                r#"Invalid arguments: ['Unknown parameter \'it\'s "q"\'. Valid parameters: []']"#,
            ),
            (
                r#"{"properties": {}}"#,
                r#"{"back\\slash\nline\ttab\r\u007f\u0085": 1}"#,
                &["Unknown parameter 'back\\slash\nline\ttab\r\u{7f}\u{85}'. Valid parameters: []"],
                r#"Invalid arguments: ["Unknown parameter 'back\\slash\nline\ttab\r\x7f\x85'. Valid parameters: []"]"#,
            ),
            (
                r#"{"properties": {}}"#,
                "{\"\u{a0}\u{200b}\u{2028}\u{e9}\u{1f600}\u{e0001}\": 1}",
                &[
                    "Unknown parameter '\u{a0}\u{200b}\u{2028}\u{e9}\u{1f600}\u{e0001}'. Valid parameters: []",
                ],
                "Invalid arguments: [\"Unknown parameter '\\xa0\\u200b\\u2028\u{e9}\u{1f600}\\U000e0001'. Valid parameters: []\"]",
            ),
            (
                r#"{"properties": {}}"#,
                "{\"\u{e000}\\u0001\": 1}",
                &["Unknown parameter '\u{e000}\u{1}'. Valid parameters: []"],
                r#"Invalid arguments: ["Unknown parameter '\ue000\x01'. Valid parameters: []"]"#,
            ),
            (
                r#"{"properties": {"a": {"type": "integer"}}, "required": ["a", "b"]}"#,
                r#"{"z": 1, "a": "x"}"#,
                &[
                    "Unknown parameter 'z'. Valid parameters: ['a']",
                    "Invalid type for parameter 'a': expected integer, got string",
                    "Missing required parameter 'b'",
                ],
                r#"Invalid arguments: ["Unknown parameter 'z'. Valid parameters: ['a']", "Invalid type for parameter 'a': expected integer, got string", "Missing required parameter 'b'"]"#,
            ),
            (
                r#"{"type": "object", "required": ["b"]}"#,
                "{}",
                &["Missing required parameter 'b'"],
                r#"Invalid arguments: ["Missing required parameter 'b'"]"#,
            ),
        ];
        let observed: Vec<(&str, &str, Vec<String>, String)> = rows
            .iter()
            .map(|(schema_text, arguments_text, _, _)| {
                let schema: Value = serde_json::from_str(schema_text).expect("a schema");
                let arguments: Map<String, Value> =
                    serde_json::from_str(arguments_text).expect("arguments");
                let errors = check(&arguments, &schema);
                let error = if errors.is_empty() {
                    String::new()
                } else {
                    refusal("s", "t", errors.clone(), &schema)["error"]
                        .as_str()
                        .expect("an error text")
                        .to_owned()
                };
                (*schema_text, *arguments_text, errors, error)
            })
            .collect();
        let wanted: Vec<(&str, &str, Vec<String>, String)> = rows
            .iter()
            .map(|(schema, arguments, errors, error)| {
                (
                    *schema,
                    *arguments,
                    errors.iter().map(|error| (*error).to_owned()).collect(),
                    (*error).to_owned(),
                )
            })
            .collect();
        assert_eq!(observed, wanted);
    }

    /// Each row is a schema, arguments, and the caller's session and project, with the
    /// arguments Python's two injection helpers leave (read-only probe of the worktree's
    /// Python).
    #[test]
    fn a_required_session_or_project_the_arguments_lack_is_the_callers() {
        let rows = [
            (
                json!({"required": ["session_id", "project_id"]}),
                json!({}),
                "sess",
                Some("proj"),
                json!({"session_id": "sess", "project_id": "proj"}),
            ),
            (
                json!({"required": ["session_id", "project_id"]}),
                json!({"session_id": "own"}),
                "sess",
                None,
                json!({"session_id": "own"}),
            ),
            (
                json!({"required": ["other"]}),
                json!({}),
                "sess",
                Some("proj"),
                json!({}),
            ),
            (
                json!({"required": "session_id"}),
                json!({}),
                "sess",
                Some("proj"),
                json!({}),
            ),
            (
                json!({"required": ["session_id"]}),
                json!({}),
                "",
                Some("proj"),
                json!({}),
            ),
        ];
        let observed: Vec<Value> = rows
            .iter()
            .map(|(schema, arguments, session, project, _)| {
                let mut arguments = arguments.as_object().expect("an object").clone();
                inject(&mut arguments, schema, Some(session), *project);
                Value::Object(arguments)
            })
            .collect();
        let wanted: Vec<Value> = rows.iter().map(|row| row.4.clone()).collect();
        assert_eq!(observed, wanted);
    }

    #[test]
    fn an_empty_schema_accepts_only_an_empty_argument_map() {
        let schema = json!({});
        let arguments = Map::from_iter([("x".to_owned(), json!(1))]);
        assert_eq!(
            check(&arguments, &schema),
            ["Unknown parameter 'x'. Valid parameters: []"]
        );
        assert!(check(&Map::new(), &schema).is_empty());
    }
}
