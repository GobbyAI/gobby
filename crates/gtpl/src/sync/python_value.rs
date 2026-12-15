//! Python representation of JSON-compatible template data.

use serde_json::{Number, Value};

use crate::agent_model::python::repr;
use crate::rule_digest::canonical_rule_json;

pub(crate) fn value_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) if number.is_f64() => {
            canonical_rule_json(&number.to_string()).expect("a finite JSON number")
        }
        Value::Number(number) => number.to_string(),
        Value::String(text) => repr(text),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(value_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => {
            let items: Vec<_> = fields
                .iter()
                .map(|(key, value)| format!("{}: {}", repr(key), value_repr(value)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

/// JSON equality with Python's numeric and boolean comparison semantics.
pub(crate) fn values_equal(left: &Value, right: &Value) -> bool {
    if left == right {
        return true;
    }
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => numbers_equal(left, right),
        (Value::Bool(value), Value::Number(number))
        | (Value::Number(number), Value::Bool(value)) => {
            numbers_equal(&Number::from(u8::from(*value)), number)
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| values_equal(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(name, left)| {
                    right
                        .get(name)
                        .is_some_and(|right| values_equal(left, right))
                })
        }
        _ => false,
    }
}

fn numbers_equal(left: &Number, right: &Number) -> bool {
    let integer = |value: &Number| {
        value
            .as_i64()
            .map(i128::from)
            .or_else(|| value.as_u64().map(i128::from))
    };
    match (integer(left), integer(right)) {
        (Some(left), Some(right)) => left == right,
        (None, None) => left.as_f64() == right.as_f64(),
        (Some(value), None) => right
            .as_f64()
            .is_some_and(|float| float.fract() == 0.0 && float as i128 == value),
        (None, Some(value)) => left
            .as_f64()
            .is_some_and(|float| float.fract() == 0.0 && float as i128 == value),
    }
}
