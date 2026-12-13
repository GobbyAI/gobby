//! JSON views for rule lists.

use serde_json::{Map, Value, json};

use super::rule_store::RuleRow;

type Body = Map<String, Value>;

fn field(body: &Body, name: &str) -> Value {
    body.get(name).cloned().unwrap_or(Value::Null)
}

fn tags(row: &RuleRow) -> Value {
    json!(row.tags)
}

pub(crate) fn detail(row: &RuleRow, body: &Body, warnings: Vec<Value>) -> Value {
    json!({
        "id": row.id,
        "name": row.name,
        "description": row.description,
        "event": field(body, "event"),
        "group": field(body, "group"),
        "when": field(body, "when"),
        "match": field(body, "match"),
        "effects": effects(body),
        "audience": field(body, "audience"),
        "agent_scope": field(body, "agent_scope"),
        "enabled": row.enabled,
        "priority": row.priority,
        "source": row.source,
        "tags": tags(row),
        "project_id": row.project_id,
        "warnings": warnings,
    })
}

/// `body.get("effects") or ([body["effect"]] if body.get("effect") else None)`.
pub(crate) fn effects(body: &Body) -> Value {
    match body.get("effects") {
        Some(effects) if truthy(effects) => effects.clone(),
        _ => match body.get("effect") {
            Some(effect) if truthy(effect) => json!([effect]),
            _ => Value::Null,
        },
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(entries) => !entries.is_empty(),
    }
}

/// `_rule_brief`.
pub(crate) fn brief(row: &RuleRow, body: &Body) -> Value {
    json!({
        "name": row.name,
        "event": field(body, "event"),
        "group": field(body, "group"),
        "enabled": row.enabled,
    })
}

/// `_rule_summary`.
pub(crate) fn summary(row: &RuleRow, body: &Body, has_template_update: bool) -> Value {
    json!({
        "id": row.id,
        "name": row.name,
        "description": row.description,
        "event": field(body, "event"),
        "effects": effects(body),
        "group": field(body, "group"),
        "when": field(body, "when"),
        "audience": field(body, "audience"),
        "agent_scope": field(body, "agent_scope"),
        "enabled": row.enabled,
        "priority": row.priority,
        "source": row.source,
        "tags": tags(row),
        "project_id": row.project_id,
        "has_template_update": has_template_update,
    })
}
