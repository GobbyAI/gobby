//! The installed policy a closure snapshot captures: `RuleDefinitionManager.list_all` and
//! `list_effective` (`src/gobby/storage/definitions/rules.py:383-413`), the
//! `installed_project_policy` reading (`src/gobby/tasks/closure_snapshot.py:73-120`) and the
//! admitted landing receipts (`closure_snapshot.py:37-70`).

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{CloseRefusal, row_error};
use crate::detail::{CLOSE_RECEIPTS, close_receipt_rows};
use crate::model::isoformat;

/// One live rule row as `RuleDefinitionRow.from_row` reads it.
pub(super) struct RuleRow {
    id: String,
    project_id: Option<String>,
    name: String,
    priority: i64,
    source: String,
    enabled: bool,
    definition: Map<String, Value>,
    /// The row as the evaluator receives it.
    value: Value,
}

/// `list_all(project_id=project)`: the project's and the global live rows, disabled included.
pub(super) async fn all(tx: &Transaction<'_>, project: Uuid) -> Result<Vec<RuleRow>, CloseRefusal> {
    let rows = tx
        .query(
            "SELECT id::text, project_id::text, name, description, enabled, enabled_pinned,
                    priority, sources::text, definition_json::text, source, tags::text,
                    created_at, updated_at, deleted_at
             FROM rule_definitions
             WHERE deleted_at IS NULL AND (project_id = $1 OR project_id IS NULL)
             ORDER BY name",
            &[&project],
        )
        .await?;
    rows.iter().map(rule_row).collect()
}

fn rule_row(row: &tokio_postgres::Row) -> Result<RuleRow, CloseRefusal> {
    let text = |idx: usize| row.try_get::<_, Option<String>>(idx).map_err(row_error);
    let time = |idx: usize| {
        row.try_get::<_, Option<DateTime<Utc>>>(idx)
            .map(|time| time.map(isoformat))
            .map_err(row_error)
    };
    let id: String = row.try_get(0).map_err(row_error)?;
    let project_id = text(1)?;
    let name: String = row.try_get(2).map_err(row_error)?;
    let enabled = row
        .try_get::<_, Option<bool>>(4)
        .map_err(row_error)?
        .unwrap_or(false);
    let priority = row
        .try_get::<_, Option<i32>>(6)
        .map_err(row_error)?
        .map_or(100, i64::from);
    let definition = match text(8)?.map(|text| serde_json::from_str::<Value>(&text)) {
        Some(Ok(Value::Object(definition))) => definition,
        _ => Map::new(),
    };
    let source = text(9)?
        .filter(|source| !source.is_empty())
        .unwrap_or_else(|| "installed".to_owned());
    let value = json!({
        "id": id,
        "project_id": project_id,
        "name": name,
        "description": text(3)?,
        "enabled": enabled,
        "enabled_pinned": row.try_get::<_, Option<bool>>(5).map_err(row_error)?.unwrap_or(false),
        "priority": priority,
        "sources": string_list(text(7)?),
        "definition_json": definition,
        "source": source,
        "tags": string_list(text(10)?),
        "created_at": time(11)?,
        "updated_at": time(12)?,
        "deleted_at": time(13)?,
    });
    Ok(RuleRow {
        id,
        project_id,
        name,
        priority,
        source,
        enabled,
        definition,
        value,
    })
}

/// `decode_json_list`: a stored list's items as strings, anything else `None`.
fn string_list(text: Option<String>) -> Value {
    match text.map(|text| serde_json::from_str::<Value>(&text)) {
        Some(Ok(Value::Array(items))) => Value::Array(
            items
                .into_iter()
                .map(|item| match item {
                    Value::String(item) => Value::String(item),
                    other => Value::String(other.to_string()),
                })
                .collect(),
        ),
        _ => Value::Null,
    }
}

/// `list_effective(project)`: a project row displaces the global row of its name, ordered by
/// priority, name in code points, then id.
pub(super) fn effective<'a>(rows: &'a [RuleRow], project: &str) -> Vec<&'a RuleRow> {
    let mut by_name: Vec<&RuleRow> = Vec::new();
    for row in rows {
        match row.project_id.as_deref() {
            Some(owner) if owner != project => continue,
            _ => {}
        }
        match by_name.iter().position(|held| held.name == row.name) {
            Some(index) if row.project_id.is_some() => by_name[index] = row,
            Some(_) => {}
            None => by_name.push(row),
        }
    }
    by_name.sort_by(|left, right| {
        (left.priority, &left.name, &left.id).cmp(&(right.priority, &right.name, &right.id))
    });
    by_name
}

impl RuleRow {
    pub(super) fn value(&self) -> &Value {
        &self.value
    }

    /// This row's `set_variable` effects on `project_policy`, by value.
    fn project_policy_values(&self) -> impl Iterator<Item = &Value> {
        self.definition
            .get("effects")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|effect| {
                effect.get("type").and_then(Value::as_str) == Some("set_variable")
                    && effect.get("variable").and_then(Value::as_str) == Some("project_policy")
            })
            .map(|effect| effect.get("value").unwrap_or(&Value::Null))
    }
}

/// `installed_project_policy`: the one policy enabled installed effects agree on, `{}` when
/// none sets it, and `None` (unavailable) for a non-installed writer or shadow, a malformed or
/// conflicting value, or non-string `security_paths`.
pub(super) fn installed_project_policy(
    rules: &[&RuleRow],
    provenance: &[RuleRow],
) -> Option<Map<String, Value>> {
    let writers: Vec<&RuleRow> = provenance
        .iter()
        .filter(|rule| rule.project_policy_values().next().is_some())
        .collect();
    let installed: Vec<&str> = writers
        .iter()
        .filter(|rule| rule.source == "installed")
        .map(|rule| rule.name.as_str())
        .collect();
    if writers.iter().any(|rule| rule.source != "installed")
        || provenance
            .iter()
            .any(|rule| rule.source != "installed" && installed.contains(&rule.name.as_str()))
    {
        return None;
    }
    let policies: Vec<&Value> = rules
        .iter()
        .filter(|rule| rule.enabled)
        .flat_map(|rule| rule.project_policy_values())
        .collect();
    let Some(first) = policies.first() else {
        return Some(Map::new());
    };
    if policies
        .iter()
        .any(|value| !value.is_object() || value != first)
    {
        return None;
    }
    let policy = first.as_object()?.clone();
    match policy.get("security_paths") {
        None => Some(policy),
        Some(Value::Array(paths)) if paths.iter().all(Value::is_string) => Some(policy),
        Some(_) => None,
    }
}

/// Read the installed project policy with the same provenance and precedence as close evidence.
pub async fn read_installed_project_policy(
    tx: &Transaction<'_>,
    project: Uuid,
) -> Result<Option<Map<String, Value>>, CloseRefusal> {
    let rows = all(tx, project).await?;
    Ok(installed_project_policy(
        &effective(&rows, &project.to_string()),
        &rows,
    ))
}

/// `_admitted_landing_receipts`. A receipt carrying `version_bump_commit` is admitted only
/// after its Git trees reproduce; that verification is a Git surface not ported here, so such
/// a receipt is withheld (fail closed).
pub(super) async fn landing_receipts(
    tx: &Transaction<'_>,
    task_id: &str,
) -> Result<Vec<Value>, CloseRefusal> {
    let rows = tx.query(CLOSE_RECEIPTS, &[&task_id]).await?;
    let receipts = close_receipt_rows(&rows).map_err(row_error)?;
    let mut admitted = Vec::new();
    for receipt in receipts.as_array().into_iter().flatten() {
        let (Some(sha), Some(recorded_at), Some(Value::Object(facts))) =
            (receipt.get(1), receipt.get(2), receipt.get(3))
        else {
            continue;
        };
        let mut facts = facts.clone();
        facts.remove("verified_version_transform");
        if facts.contains_key("version_bump_commit") {
            continue;
        }
        admitted.push(json!({"commit_sha": sha, "recorded_at": recorded_at, "facts": facts}));
    }
    Ok(admitted)
}
