use std::borrow::Cow;

use gobby_core::json::python_float_repr;
use gobby_core::pydantic_int::strip_underscores;
use serde_json::{Number, Value, json};

use crate::mcp::py_text::decimal_digit;

use super::NullPolicy;
use super::schema::{primary_type, resolve, union_branches};

// Bound combinator expansion independently of raw reply size. A limit leaves the entire reply intact.
const MAX_SCHEMA_VISITS: usize = 250_000;
const MAX_SCHEMA_STACK: usize = 128;
const MAX_REPORT_PATH_BYTES: usize = 8_192;
const MAX_DEVIATIONS: usize = 50;

pub(super) struct RepairLimit;

type Keep = Result<bool, RepairLimit>;

#[derive(Default)]
pub(super) struct Report {
    pub(super) deviations: Vec<Value>,
    pub(super) truncated: usize,
}

pub(super) struct Repair<'a> {
    pub(super) report: Report,
    document: &'a Value,
    policy: NullPolicy,
    visits: usize,
    path: String,
    active: Vec<(&'a Value, usize)>,
}

impl<'a> Repair<'a> {
    pub(super) fn new(document: &'a Value, policy: NullPolicy) -> Self {
        Self {
            report: Report::default(),
            document,
            policy,
            visits: 0,
            path: "$".into(),
            active: Vec::new(),
        }
    }

    pub(super) fn root(&mut self, value: &mut Value, schema: &'a Value) -> Keep {
        let result = self.apply(value, schema, 0);
        if result.is_err() {
            tracing::debug!("MCP output repair exceeded its traversal budget");
        }
        result
    }

    fn record(&mut self, expected: &str, actual: &str, action: &str) {
        if self.report.deviations.len() == MAX_DEVIATIONS {
            self.report.truncated += 1;
            return;
        }
        self.report.deviations.push(json!({
            "path": self.path, "expected": expected, "actual": actual, "action": action
        }));
    }

    fn apply(&mut self, value: &mut Value, schema: &'a Value, value_depth: usize) -> Keep {
        self.visits += 1;
        if self.visits > MAX_SCHEMA_VISITS
            || self.active.len() >= MAX_SCHEMA_STACK
            || self.path.len() > MAX_REPORT_PATH_BYTES
        {
            return Err(RepairLimit);
        }
        let schema = resolve(schema, self.document);
        if !schema.is_object()
            || self
                .active
                .iter()
                .any(|(ancestor, depth)| *depth == value_depth && std::ptr::eq(*ancestor, schema))
        {
            return Ok(true);
        }
        // At a given depth, active frames share the same value node; siblings run sequentially.
        self.active.push((schema, value_depth));
        let keep = self.apply_resolved(value, schema, value_depth);
        self.active.pop();
        keep
    }

    fn apply_resolved(&mut self, value: &mut Value, schema: &'a Value, value_depth: usize) -> Keep {
        if let Some(branches) = schema.get("allOf").and_then(Value::as_array) {
            for branch in branches {
                if !self.apply(value, branch, value_depth)? {
                    return Ok(false);
                }
            }
        }
        let expected = primary_type(schema);
        if value.is_null() {
            if nullable(schema, self.document, 0, &mut self.visits)? {
                return Ok(true);
            }
            let expected = expected
                .or_else(|| select_branch(value, schema, self.document).and_then(primary_type));
            return Ok(expected.is_none_or(|expected| self.repair_null(value, expected)));
        }
        let Some(expected) = expected else {
            return match select_branch(value, schema, self.document) {
                Some(branch) => self.apply(value, branch, value_depth),
                None => Ok(true),
            };
        };
        let actual = json_type(value);
        if matches!(expected, "object" | "array") {
            if actual != expected {
                let parsed = value
                    .as_str()
                    .and_then(|text| serde_json::from_str::<Value>(text).ok())
                    .filter(|parsed| json_type(parsed) == expected);
                let Some(parsed) = parsed else {
                    self.record(expected, actual, "unchanged");
                    return Ok(true);
                };
                self.record(expected, actual, "parsed_json");
                *value = parsed;
            }
            self.repair_children(value, schema, value_depth + 1)?;
        } else if actual != expected && !(expected == "number" && actual == "integer") {
            if let Some(coerced) = coerce_scalar(value, expected) {
                self.record(expected, actual, "coerced");
                *value = coerced;
            } else {
                self.record(expected, actual, "unchanged");
            }
        }
        Ok(true)
    }

    fn repair_null(&mut self, value: &mut Value, expected: &str) -> bool {
        if self.policy == NullPolicy::Empty {
            let empty = match expected {
                "object" => Some(json!({})),
                "array" => Some(json!([])),
                "boolean" => Some(Value::Bool(false)),
                "number" | "integer" => Some(Value::Number(Number::from(0))),
                "string" => Some(Value::String(String::new())),
                _ => None,
            };
            if let Some(empty) = empty {
                self.record(expected, "null", "replaced_with_empty");
                *value = empty;
                return true;
            }
        }
        self.record(expected, "null", "dropped");
        false
    }

    fn repair_children(
        &mut self,
        value: &mut Value,
        schema: &'a Value,
        value_depth: usize,
    ) -> Result<(), RepairLimit> {
        let parent = self.path.len();
        if let Value::Object(properties) = value {
            let definitions = schema.get("properties").and_then(Value::as_object);
            let additional = schema
                .get("additionalProperties")
                .filter(|value| value.is_object());
            if definitions.is_none() && additional.is_none() {
                return Ok(());
            }
            for (key, mut child) in std::mem::take(properties) {
                let definition = definitions
                    .and_then(|definitions| definitions.get(&key))
                    .filter(|definition| !definition.is_null())
                    .or(additional);
                if let Some(definition) = definition {
                    self.path.push('.');
                    self.path.push_str(&key);
                    let keep = self.apply(&mut child, definition, value_depth)?;
                    self.path.truncate(parent);
                    if !keep {
                        continue;
                    }
                }
                properties.insert(key, child);
            }
        } else if let Value::Array(items) = value
            && let Some(item_schema) = schema.get("items").filter(|item| item.is_object())
        {
            let original = std::mem::take(items);
            items.reserve(original.len());
            for (index, mut item) in original.into_iter().enumerate() {
                self.path.push('[');
                self.path.push_str(&index.to_string());
                self.path.push(']');
                let keep = self.apply(&mut item, item_schema, value_depth)?;
                self.path.truncate(parent);
                if keep {
                    items.push(item);
                }
            }
        }
        Ok(())
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn nullable(
    schema: &Value,
    document: &Value,
    depth: usize,
    visits: &mut usize,
) -> Result<bool, RepairLimit> {
    *visits += 1;
    if *visits > MAX_SCHEMA_VISITS {
        return Err(RepairLimit);
    }
    if schema.get("nullable").and_then(Value::as_bool) == Some(true)
        || schema.get("type").is_some_and(|kind| {
            kind == "null"
                || kind
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "null"))
        })
        || schema
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|values| values.iter().any(Value::is_null))
    {
        return Ok(true);
    }
    if depth < 8 {
        for branch in union_branches(schema) {
            if nullable(resolve(branch, document), document, depth + 1, visits)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn select_branch<'a>(value: &Value, schema: &'a Value, document: &'a Value) -> Option<&'a Value> {
    let actual = json_type(value);
    let mut first = None;
    for branch in union_branches(schema) {
        let branch = resolve(branch, document);
        let Some(kind) = primary_type(branch) else {
            continue;
        };
        if kind == actual {
            return Some(branch);
        }
        first.get_or_insert(branch);
    }
    first
}

fn integer(text: &str) -> Option<Number> {
    text.parse::<i64>()
        .map(Number::from)
        .or_else(|_| text.parse::<u64>().map(Number::from))
        .ok()
}

fn python_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || matches!(c as u32, 0x1c..=0x1f))
}

fn numeric_text(text: &str) -> Option<Cow<'_, str>> {
    let ascii = if text.is_ascii() {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(
            text.chars()
                .map(|character| {
                    Some(character)
                        .filter(char::is_ascii)
                        .or_else(|| decimal_digit(character))
                })
                .collect::<Option<String>>()?,
        )
    };
    if !ascii.contains('_') {
        return Some(ascii);
    }
    let bytes = ascii.as_bytes();
    let valid_separators = bytes.iter().enumerate().all(|(index, byte)| {
        *byte != b'_'
            || (index > 0
                && bytes[index - 1].is_ascii_digit()
                && bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
    });
    if !valid_separators {
        return None;
    }
    strip_underscores(&ascii).map(Cow::Owned)
}

fn coerce_scalar(value: &Value, expected: &str) -> Option<Value> {
    match (value, expected) {
        (Value::Bool(boolean), "string") => Some(Value::String(boolean.to_string())),
        (Value::Number(number), "string") => {
            let text = if number.is_f64() {
                python_float_repr(number.as_f64()?)
            } else {
                number.to_string()
            };
            Some(Value::String(text))
        }
        (Value::Number(number), "integer") => {
            let number = number.as_f64()?;
            if number.fract() == 0.0 {
                integer(&format!("{number:.0}")).map(Value::Number)
            } else {
                None
            }
        }
        (Value::String(text), "integer") => {
            integer(&numeric_text(python_strip(text))?).map(Value::Number)
        }
        (Value::String(text), "number") => {
            let source = python_strip(text);
            let text = numeric_text(source)?;
            let digits = text.strip_prefix(['+', '-']).unwrap_or(&text);
            // Underscores take Python's float path even when the normalized digits are integral.
            if !source.contains('_')
                && !digits.is_empty()
                && digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                integer(&text).map(Value::Number)
            } else {
                Number::from_f64(text.parse().ok()?).map(Value::Number)
            }
        }
        (Value::String(text), "boolean") => {
            match python_strip(text).to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Some(Value::Bool(true)),
                "false" | "0" | "no" => Some(Value::Bool(false)),
                _ => None,
            }
        }
        (Value::Number(number), "boolean") => match number.as_u64() {
            Some(0) => Some(Value::Bool(false)),
            Some(1) => Some(Value::Bool(true)),
            _ => None,
        },
        _ => None,
    }
}
