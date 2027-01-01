//! Resolution and discovery of stored pipeline definitions.

use std::collections::{BTreeSet, HashMap};

use gobby_core::domain_error::DomainError;
use gobby_runtime::pystr;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::model::{invalid, normalize};
use crate::store::PipelineDefinitionRow;

#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveredPipeline {
    pub id: Uuid,
    pub name: String,
    pub is_project: bool,
    pub definition: Value,
}

/// Resolve a name within a snapshot of live definitions, applying inheritance from the same scope.
pub fn resolve(
    rows: &[PipelineDefinitionRow],
    name: &str,
    project: Option<Uuid>,
) -> Result<Option<Value>, DomainError> {
    let mut globals = HashMap::new();
    let mut locals = HashMap::new();
    for row in rows.iter().filter(|row| row.deleted_at.is_none()) {
        match row.project_id {
            None => globals.insert(row.name.as_str(), row),
            Some(scope) if Some(scope) == project => locals.insert(row.name.as_str(), row),
            _ => continue,
        };
    }
    let mut chain = Vec::new();
    let mut visited = BTreeSet::new();
    let mut next = Some(name);
    while let Some(candidate) = next {
        if !visited.insert(candidate) {
            return Err(invalid(format!(
                "Circular 'extends' detected in DB pipelines: {candidate}"
            )));
        }
        let global = globals.get(candidate).copied();
        let Some(row) = locals.get(candidate).copied().or(global) else {
            break;
        };
        if row.project_id.is_some()
            && global.is_some_and(|row| tagged(row, "gobby"))
            && !allows_override(row)
        {
            return Err(invalid(format!(
                "Project workflow definition '{candidate}' conflicts with a bundled Gobby template. \
                 Add `override: true` to the project-local copy to make the override explicit."
            )));
        }
        next = match row.definition_json.get("extends") {
            None => None,
            Some(parent) => Some(parent.as_str().ok_or_else(|| {
                invalid(format!(
                    "Failed to parse DB pipeline '{candidate}': extends must be a string"
                ))
            })?),
        };
        chain.push(row);
    }

    let mut parent = None;
    for row in chain.into_iter().rev() {
        parent = Some(build_model(row, parent, true).map_err(|error| {
            invalid(format!(
                "Failed to parse DB pipeline '{}': {}",
                row.name,
                error.message()
            ))
        })?);
    }
    Ok(parent)
}

/// Discover enabled valid rows from a snapshot. An unscoped list includes every project.
pub fn discover(rows: &[PipelineDefinitionRow], project: Option<Uuid>) -> Vec<DiscoveredPipeline> {
    let mut discovered = HashMap::<&str, DiscoveredPipeline>::new();
    for row in rows {
        if !row.enabled
            || row.deleted_at.is_some()
            || project.is_some() && row.project_id.is_some() && row.project_id != project
        {
            continue;
        }
        let is_project = row.project_id.is_some();
        if !is_project
            && discovered
                .get(row.name.as_str())
                .is_some_and(|entry| entry.is_project)
        {
            continue;
        }
        if let Ok(definition) = build_model(row, None, false) {
            discovered.insert(
                row.name.as_str(),
                DiscoveredPipeline {
                    id: row.id,
                    name: row.name.clone(),
                    is_project,
                    definition,
                },
            );
        }
    }
    let mut results: Vec<_> = discovered.into_values().collect();
    results.sort_by(|left, right| {
        right
            .is_project
            .cmp(&left.is_project)
            .then_with(|| priority(&left.definition).cmp(&priority(&right.definition)))
            .then_with(|| left.name.cmp(&right.name))
    });
    results
}

fn allows_override(row: &PipelineDefinitionRow) -> bool {
    tagged(row, "override")
        || tagged(row, "override:true")
        || row.definition_json.get("override") == Some(&Value::Bool(true))
}

fn tagged(row: &PipelineDefinitionRow, tag: &str) -> bool {
    row.tags
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|value| value.eq_ignore_ascii_case(tag))
}

fn priority(model: &Value) -> i128 {
    let value = &model["priority"];
    value
        .as_i64()
        .map(i128::from)
        .or_else(|| value.as_u64().map(i128::from))
        .unwrap_or(100)
}

fn build_model(
    row: &PipelineDefinitionRow,
    parent: Option<Value>,
    canonical_name: bool,
) -> Result<Value, DomainError> {
    let mut fields = row.definition_json.as_object().cloned().ok_or_else(|| {
        invalid(format!(
            "Pipeline '{}' has a non-object definition_json",
            row.name
        ))
    })?;
    if canonical_name {
        fields.insert("name".into(), json!(row.name));
    }
    fields.insert(
        "tags".into(),
        json!(row.tags.as_deref().unwrap_or_default()),
    );
    if let Some(Value::Object(mut inherited)) = parent {
        merge_fields(&mut inherited, fields)?;
        fields = inherited;
    }
    fields.insert("enabled".into(), json!(row.enabled));
    if !row.version.is_empty() {
        fields.insert("version".into(), json!(row.version));
    }
    validate_references(&fields)?;
    normalize(Value::Object(fields))
}

fn merge_fields(
    parent: &mut Map<String, Value>,
    child: Map<String, Value>,
) -> Result<(), DomainError> {
    for (key, value) in child {
        if let Some(Value::Object(fields)) = parent.get_mut(&key)
            && let Value::Object(child_fields) = value
        {
            merge_fields(fields, child_fields)?;
        } else if matches!(key.as_str(), "phases" | "steps")
            && (parent.contains_key("phases") || parent.contains_key("steps"))
        {
            let key = if parent.contains_key("phases") {
                "phases"
            } else {
                "steps"
            };
            let parent_steps = parent
                .get("phases")
                .filter(|value| value.as_array().is_some_and(|steps| !steps.is_empty()))
                .or_else(|| parent.get("steps"))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let Value::Array(child_steps) = value else {
                return Err(invalid("Pipeline steps must be a list"));
            };
            let steps = merge_steps(parent_steps, child_steps)?;
            parent.insert(key.into(), Value::Array(steps));
        } else {
            parent.insert(key, value);
        }
    }
    Ok(())
}

fn merge_steps(parent: &[Value], child: Vec<Value>) -> Result<Vec<Value>, DomainError> {
    let key = if parent
        .first()
        .or_else(|| child.first())
        .is_some_and(|step| step.get("id").is_some())
    {
        "id"
    } else {
        "name"
    };
    let mut steps = Vec::<Map<String, Value>>::with_capacity(parent.len() + child.len());
    let mut positions = HashMap::<String, usize>::new();
    for value in parent.iter().cloned().chain(child) {
        let Value::Object(fields) = value else {
            return Err(invalid("Pipeline step must be an object"));
        };
        let Some(id) = fields.get(key) else {
            continue;
        };
        let Some(id) = id.as_str() else {
            return Err(invalid(format!("Pipeline step {key} must be a string")));
        };
        if let Some(&index) = positions.get(id) {
            steps[index].extend(fields);
        } else {
            positions.insert(id.to_owned(), steps.len());
            steps.push(fields);
        }
    }
    Ok(steps.into_iter().map(Value::Object).collect())
}

fn validate_references(fields: &Map<String, Value>) -> Result<(), DomainError> {
    let steps = fields
        .get("steps")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let ids: BTreeSet<_> = steps.iter().filter_map(step_id).collect();
    let mut earlier = BTreeSet::new();
    for (index, step) in steps.iter().enumerate() {
        for field in ["prompt", "condition", "input", "exec"] {
            let Some(text) = step[field].as_str() else {
                continue;
            };
            for reference in step_references(text) {
                if earlier.contains(reference) {
                    continue;
                }
                let fallback = || format!("step_{index}");
                let owner = step_id(step).map_or_else(fallback, str::to_owned);
                if ids.contains(reference) {
                    let available = if earlier.is_empty() {
                        "(none)".into()
                    } else {
                        display_ids(&earlier)
                    };
                    return Err(invalid(format!(
                        "Step '{owner}' {field} references step '{reference}' which appears later in the \
                         pipeline. Steps can only reference earlier steps. Valid references: {available}"
                    )));
                }
                return Err(invalid(format!(
                    "Step '{owner}' {field} references unknown step '{reference}'. Valid steps: {}",
                    display_ids(&ids)
                )));
            }
        }
        earlier.extend(step_id(step));
    }
    validate_completion_checks(steps)?;
    if let Some(outputs) = fields.get("outputs").and_then(Value::as_object) {
        for (name, value) in outputs {
            let Some(text) = value.as_str() else { continue };
            if let Some(reference) =
                step_references(text).find(|reference| !ids.contains(reference))
            {
                return Err(invalid(format!(
                    "Pipeline output '{name}' references unknown step '{reference}'. Valid steps: {}",
                    display_ids(&ids)
                )));
            }
        }
    }
    Ok(())
}

fn step_id(step: &Value) -> Option<&str> {
    step.get("id")?.as_str().filter(|id| !id.is_empty())
}

fn display_ids(ids: &BTreeSet<&str>) -> String {
    let values: Vec<_> = ids.iter().map(|id| pystr::repr(id)).collect();
    format!("[{}]", values.join(", "))
}

fn step_references(text: &str) -> impl Iterator<Item = &str> {
    text.split('$').skip(1).filter_map(|suffix| {
        let (id, suffix) = identifier(suffix, false)?;
        (id != "inputs" && (suffix.starts_with(".output") || suffix.starts_with(".approved")))
            .then_some(id)
    })
}

fn identifier(text: &str, dotted: bool) -> Option<(&str, &str)> {
    let first = *text.as_bytes().first()?;
    if first != b'_' && !first.is_ascii_alphabetic() {
        return None;
    }
    let end = text
        .bytes()
        .position(|byte| !(byte.is_ascii_alphanumeric() || byte == b'_' || dotted && byte == b'.'))
        .unwrap_or(text.len());
    Some(text.split_at(end))
}

fn validate_completion_checks(steps: &[Value]) -> Result<(), DomainError> {
    let mut completed = BTreeSet::new();
    for step in steps {
        let Some(condition) = step["condition"].as_str() else {
            continue;
        };
        let fail_branch = step["mcp"]["tool"] == "fail_pipeline";
        let checks: Vec<_> = completed_checks(condition).collect();
        for &(id, field, equality) in &checks {
            if fail_branch && !equality && completed.contains(&(id, field)) {
                let name = step["id"].as_str().unwrap_or("<unknown>");
                return Err(invalid(format!(
                    "fail_pipeline step '{name}' checks steps.{id}.output.{field} != 'completed' \
                     after a matching completed check. Place fail_pipeline before the completed path."
                )));
            }
        }
        completed.extend(
            checks
                .into_iter()
                .filter_map(|(id, field, equality)| equality.then_some((id, field))),
        );
    }
    Ok(())
}

fn completed_checks(condition: &str) -> impl Iterator<Item = (&str, &str, bool)> {
    condition
        .match_indices("steps.")
        .filter_map(|(index, prefix)| {
            let before = condition[..index].chars().next_back();
            if before.is_some_and(|ch| ch == '_' || ch.is_alphanumeric()) {
                return None;
            }
            let (id, suffix) = identifier(&condition[index + prefix.len()..], false)?;
            let (field, suffix) = identifier(suffix.strip_prefix(".output.")?, true)?;
            let suffix = suffix.trim_start_matches(pystr::isspace);
            let (operator, suffix) = suffix.split_at_checked(2)?;
            if !matches!(operator, "==" | "!=") {
                return None;
            }
            let text = suffix
                .trim_start_matches(pystr::isspace)
                .strip_prefix(['\'', '"'])?;
            text.strip_prefix("completed")?.strip_prefix(['\'', '"'])?;
            Some((id, field, operator == "=="))
        })
}
