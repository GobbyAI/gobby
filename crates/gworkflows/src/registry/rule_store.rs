//! Storage for the native rule registry.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_templates::sync::rules::touch_revision_in_pool;
use serde_json::Value;
use uuid::Uuid;

use crate::condition::value::{Builtin, Value as PyValue, call_builtin};

/// The columns every read selects, in `RuleRow` order.
const COLUMNS: &str = "id::text, name, description, enabled, priority, source, tags::text, \
     project_id::text, definition_json::text, sources::text";

pub(super) async fn import_checkout(
    txn: &Transaction<'_>,
    project: Option<Uuid>,
    machine: Option<Uuid>,
) -> Result<(Option<Uuid>, Option<String>), TransactionError> {
    let Some(project) = project else {
        return Ok((None, None));
    };
    let row = txn
        .query_opt(
            "SELECT c.root_path FROM projects p LEFT JOIN project_checkouts c
            ON p.id = c.project_id AND c.machine_id = $2
         WHERE p.id = $1",
            &[&project, &machine],
        )
        .await?;
    match row {
        Some(row) => Ok((
            Some(project),
            row.try_get(0).map_err(TransactionError::Server)?,
        )),
        None => Ok((None, None)),
    }
}

pub(super) async fn audit_entries(
    txn: &Transaction<'_>,
    session: Option<Uuid>,
    limit: i64,
) -> Result<Vec<Value>, TransactionError> {
    let rows = txn
        .query(
            "SELECT jsonb_build_object(
             'id', id,
             'timestamp', to_char(timestamp AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS') ||
                 CASE WHEN EXTRACT(MICROSECONDS FROM timestamp)::int % 1000000 = 0 THEN ''
                 ELSE to_char(timestamp AT TIME ZONE 'UTC', '.US') END || '+00:00',
             'event_type', event_type, 'tool_name', tool_name, 'rule_id', rule_id,
             'result', result, 'reason', reason
         ) FROM workflow_audit_log
         WHERE ($1::uuid IS NULL OR session_id = $1)
         ORDER BY timestamp DESC LIMIT $2",
            &[&session, &limit],
        )
        .await?;
    rows.iter()
        .map(|row| row.try_get(0).map_err(TransactionError::Server))
        .collect()
}

/// One live or tombstoned registry row, as `RuleDefinitionRow.from_row` reads it.
#[derive(Clone, Debug)]
pub(crate) struct RuleRow {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub priority: i32,
    pub source: String,
    /// The decoded tags in the Python row representation.
    pub tags: Option<Vec<String>>,
    pub project_id: Option<String>,
    /// The stored body text. Python decodes it lazily, so a body that is not a JSON object
    /// fails only where the body is read.
    pub definition: Option<String>,
    pub sources: Option<String>,
}

macro_rules! rule_row {
    ($row:expr) => {{
        let row = $row;
        let tags: Option<String> = row.try_get(6).map_err(TransactionError::Server)?;
        RuleRow {
            id: row.try_get(0).map_err(TransactionError::Server)?,
            name: row.try_get(1).map_err(TransactionError::Server)?,
            description: row.try_get(2).map_err(TransactionError::Server)?,
            enabled: row.try_get(3).map_err(TransactionError::Server)?,
            priority: row.try_get(4).map_err(TransactionError::Server)?,
            source: row.try_get(5).map_err(TransactionError::Server)?,
            tags: decode_tags(tags.as_deref())?,
            project_id: row.try_get(7).map_err(TransactionError::Server)?,
            definition: row.try_get(8).map_err(TransactionError::Server)?,
            sources: row.try_get(9).map_err(TransactionError::Server)?,
        }
    }};
}

impl RuleRow {
    /// `_rule_body`: the stored body when it is a JSON object with an `event` key.
    pub fn body(&self) -> Result<serde_json::Map<String, Value>, BodyUnreadable> {
        let body = self.stored_object()?;
        if body.contains_key("event") {
            Ok(body)
        } else {
            Err(BodyUnreadable)
        }
    }

    /// Decode a stored object before applying detail requirements.
    pub(super) fn stored_object(&self) -> Result<serde_json::Map<String, Value>, BodyUnreadable> {
        let text = self.definition.as_deref().ok_or(BodyUnreadable)?;
        match serde_json::from_str(text) {
            Ok(Value::Object(body)) => Ok(body),
            _ => Err(BodyUnreadable),
        }
    }

    /// The stored tags as Python's `row.tags`: a list, or `None`.
    pub fn tag_names(&self) -> impl Iterator<Item = &str> {
        self.tags
            .as_deref()
            .into_iter()
            .flatten()
            .map(String::as_str)
    }
}

/// A stored body `_rule_body` refuses: not JSON, not an object, or without `event`.
#[derive(Debug)]
pub(crate) struct BodyUnreadable;

#[derive(Debug)]
pub(crate) enum ReadError {
    Database(TransactionError),
    TagFormat,
}

impl From<TransactionError> for ReadError {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => std::fmt::Display::fmt(error, formatter),
            Self::TagFormat => formatter.write_str("Rule tag cannot be converted to text"),
        }
    }
}

/// Python's row decoder accepts arrays and JSON strings containing arrays.
fn decode_tags(raw: Option<&str>) -> Result<Option<Vec<String>>, ReadError> {
    let tags = match raw.and_then(|raw| serde_json::from_str(raw).ok()) {
        Some(Value::Array(tags)) => tags,
        Some(Value::String(text)) => match serde_json::from_str(&text) {
            Ok(Value::Array(tags)) => tags,
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    tags.into_iter()
        .map(|tag| {
            if let Value::String(tag) = tag {
                return Ok(tag);
            }
            let tag = PyValue::from_json(&tag).map_err(|_| ReadError::TagFormat)?;
            match call_builtin(Builtin::Str, vec![tag], Vec::new()) {
                Ok(PyValue::Str(tag)) => Ok(tag.to_string()),
                _ => Err(ReadError::TagFormat),
            }
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// A body key a list is narrowed to (`list_by_event`, `list_by_group`), with its value.
#[derive(Clone, Copy)]
pub(crate) enum BodyFilter<'a> {
    Event(&'a str),
    Group(&'a str),
}

/// `list_definition_rows` (_shared.py:272-300): live rows, of `project` and global when a
/// project is given, else of every project. A body filter orders by priority, then name
/// (rules.py:435-474); an unfiltered list orders by name.
pub(crate) async fn list_live(
    txn: &Transaction<'_>,
    project: Option<&str>,
    enabled: Option<bool>,
    filter: Option<BodyFilter<'_>>,
) -> Result<Vec<RuleRow>, ReadError> {
    let (key, value) = match filter {
        Some(BodyFilter::Event(event)) => (Some("event"), Some(event)),
        Some(BodyFilter::Group(group)) => (Some("group"), Some(group)),
        None => (None, None),
    };
    let sql = format!(
        "SELECT {COLUMNS} FROM rule_definitions WHERE deleted_at IS NULL \
         AND ($1::text IS NULL OR project_id = $1::text::uuid OR project_id IS NULL) \
         AND ($2::bool IS NULL OR enabled = $2) \
         AND ($3::text IS NULL OR definition_json->>$4::text = $3) \
         ORDER BY CASE WHEN $3::text IS NULL THEN 0 ELSE priority END, name"
    );
    let rows = txn.query(&sql, &[&project, &enabled, &value, &key]).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(rule_row!(row));
    }
    Ok(out)
}

/// The matching live project rule wins over a global rule with the same name.
pub(crate) async fn by_name(
    txn: &Transaction<'_>,
    name: &str,
    project: Option<&str>,
) -> Result<Option<RuleRow>, ReadError> {
    find_name(txn, name, project, "").await
}

pub(super) async fn lock_name(
    txn: &Transaction<'_>,
    name: &str,
    project: Option<&str>,
) -> Result<Option<RuleRow>, ReadError> {
    find_name(txn, name, project, " FOR UPDATE").await
}

async fn find_name(
    txn: &Transaction<'_>,
    name: &str,
    project: Option<&str>,
    lock: &str,
) -> Result<Option<RuleRow>, ReadError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM rule_definitions WHERE name = $1 AND deleted_at IS NULL \
         AND (project_id::text = $2 OR project_id IS NULL) \
         ORDER BY project_id NULLS LAST LIMIT 1{lock}"
    );
    match txn.query_opt(&sql, &[&name, &project]).await? {
        Some(row) => Ok(Some(rule_row!(&row))),
        None => Ok(None),
    }
}

pub(super) async fn lock_source_row(
    txn: &Transaction<'_>,
    id: &str,
    source: &str,
) -> Result<Option<RuleRow>, ReadError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM rule_definitions WHERE id = $1::text::uuid \
         AND source = $2 AND deleted_at IS NULL FOR UPDATE"
    );
    match txn.query_opt(&sql, &[&id, &source]).await? {
        Some(row) => Ok(Some(rule_row!(&row))),
        None => Ok(None),
    }
}

pub(super) async fn name_taken(
    txn: &Transaction<'_>,
    name: &str,
    id: &str,
) -> Result<bool, TransactionError> {
    txn.query_opt(
        "SELECT 1 FROM rule_definitions WHERE name = $1 AND id <> $2::text::uuid \
         AND deleted_at IS NULL LIMIT 1",
        &[&name, &id],
    )
    .await
    .map(|row| row.is_some())
}

#[derive(Default)]
pub(super) struct RuleUpdate {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub priority: Option<i32>,
    pub tags: Option<Value>,
    pub definition: Option<serde_json::Map<String, Value>>,
}

impl RuleUpdate {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && !self.has_other_fields()
    }

    pub fn disable_only(&self) -> bool {
        self.enabled == Some(false) && !self.has_other_fields()
    }

    fn has_other_fields(&self) -> bool {
        self.name.is_some()
            || self.description.is_some()
            || self.priority.is_some()
            || self.tags.is_some()
            || self.definition.is_some()
    }
}

pub(super) async fn update_locked(
    txn: &Transaction<'_>,
    id: &str,
    fields: &RuleUpdate,
) -> Result<RuleRow, ReadError> {
    let columns = [
        fields.name.as_ref().map(|_| "name = input.new_name"),
        fields
            .description
            .as_ref()
            .map(|_| "description = input.new_description"),
        fields
            .enabled
            .map(|_| "enabled = input.new_enabled, enabled_pinned = true"),
        fields.priority.map(|_| "priority = input.new_priority"),
        fields.tags.as_ref().map(|_| "tags = input.new_tags"),
        fields
            .definition
            .as_ref()
            .map(|_| "definition_json = input.new_definition"),
        Some("updated_at = clock_timestamp()"),
    ];
    let assignments = columns.into_iter().flatten().collect::<Vec<_>>().join(", ");
    let sql = format!(
        "WITH input AS (SELECT $2::text AS new_name, $3::text AS new_description, \
         $4::bool AS new_enabled, $5::int AS new_priority, $6::text::jsonb AS new_tags, \
         $7::text::jsonb AS new_definition) \
         UPDATE rule_definitions SET {assignments} FROM input \
         WHERE id = $1::text::uuid RETURNING {COLUMNS}"
    );
    let tags = fields.tags.as_ref().map(Value::to_string);
    let definition = fields
        .definition
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .expect("JSON values serialize to JSON text");
    let description = fields.description.as_ref().and_then(Option::as_deref);
    let row = txn
        .query_one(
            &sql,
            &[
                &id,
                &fields.name,
                &description,
                &fields.enabled,
                &fields.priority,
                &tags,
                &definition,
            ],
        )
        .await?;
    let row = rule_row!(&row);
    touch_revision_in_pool(txn, "rules").await?;
    Ok(row)
}

/// Tombstone a locked live row and publish its revision in the same transaction.
pub(super) async fn tombstone_locked(
    txn: &Transaction<'_>,
    id: &str,
) -> Result<(), TransactionError> {
    txn.query_one(
        "UPDATE rule_definitions \
         SET deleted_at = statement_timestamp(), updated_at = statement_timestamp() \
         WHERE id = $1::text::uuid AND deleted_at IS NULL RETURNING 1",
        &[&id],
    )
    .await?;
    touch_revision_in_pool(txn, "rules").await?;
    Ok(())
}

/// Publish one globally scoped HTTP-authored rule and its revision together.
pub(crate) async fn insert_custom(
    txn: &Transaction<'_>,
    name: &str,
    body: &Value,
) -> Result<RuleRow, ReadError> {
    let tags = body
        .get("tags")
        .filter(|tags| tags.as_array().is_some_and(|items| !items.is_empty()))
        .map_or_else(|| r#"["user"]"#.to_owned(), Value::to_string);
    let sql = format!(
        "INSERT INTO rule_definitions \
         (id, name, enabled, enabled_pinned, priority, definition_json, source, tags, \
          created_at, updated_at) \
         VALUES (gen_random_uuid(), $1, true, false, 100, $2::text::jsonb, 'custom', \
                 $3::text::jsonb, clock_timestamp(), clock_timestamp()) RETURNING {COLUMNS}"
    );
    let row = txn
        .query_one(&sql, &[&name, &body.to_string(), &tags])
        .await?;
    let row = rule_row!(&row);
    touch_revision_in_pool(txn, "rules").await?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::validation;
    use super::RuleRow;

    #[test]
    fn incomplete_stored_object_is_classified_for_writer_policy() {
        let row = RuleRow {
            id: "synthetic-id".into(),
            name: "synthetic-rule".into(),
            description: None,
            enabled: true,
            priority: 0,
            source: "installed".into(),
            tags: None,
            project_id: None,
            sources: None,
            definition: Some(
                json!({
                    "effects": [{"type": "set_variable", "variable": "_agent_type", "value": "synthetic"}]
                })
                .to_string(),
            ),
        };

        assert!(row.body().is_err());
        let reserved = row
            .stored_object()
            .ok()
            .as_ref()
            .and_then(validation::reserved_writer);
        assert_eq!(reserved.as_deref(), Some("_agent_type"));
    }
}
