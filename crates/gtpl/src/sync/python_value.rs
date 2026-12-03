//! Python representation of JSON-compatible template data.

use serde_json::Value;

use crate::agent_model::python::repr;
use crate::rule_digest::canonical_rule_json;

pub(super) fn value_repr(value: &Value) -> String {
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
