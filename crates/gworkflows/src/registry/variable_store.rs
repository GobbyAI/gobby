//! Typed rows and transactions for variable definitions.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::presence::Presence;
use gobby_templates::sync::rules::touch_revision_in_pool;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::condition::value::{Builtin, Value as PythonValue, call_builtin};

const TABLE: &str = "session_variable_defaults";
const COLUMNS: &str = "id::text, name, description, enabled, default_value::text, source, \
    tags::text, project_id::text";
const TIMESTAMPS: &str = "to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US'), \
    to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US'), \
    to_char(deleted_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US')";

pub(super) struct VariableRow {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub value: Value,
    pub source: String,
    pub tags: Option<Vec<String>>,
    pub project_id: Option<String>,
}

impl VariableRow {
    pub(super) fn summary(&self) -> Map<String, Value> {
        Map::from_iter([
            ("id".into(), json!(self.id)),
            ("name".into(), json!(self.name)),
            ("variable".into(), json!(self.name)),
            ("value".into(), self.value.clone()),
            ("description".into(), json!(self.description)),
            ("enabled".into(), Value::Bool(self.enabled)),
            ("source".into(), json!(self.source)),
            ("tags".into(), json!(self.tags)),
            ("project_id".into(), json!(self.project_id)),
        ])
    }
}

pub(super) struct DefinitionRow {
    pub variable: VariableRow,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

#[derive(Debug)]
pub(super) enum StoreError {
    Database,
    InvalidJson,
    Conflict,
    NotFound,
}

impl From<TransactionError> for StoreError {
    fn from(_: TransactionError) -> Self {
        Self::Database
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(_: serde_json::Error) -> Self {
        Self::InvalidJson
    }
}

fn iso_time(raw: &str) -> String {
    let value = raw.strip_suffix(".000000").unwrap_or(raw);
    format!("{value}+00:00")
}

fn decode_value(raw: Option<&str>) -> Result<Value, serde_json::Error> {
    let Some(raw) = raw else {
        return Ok(Value::Null);
    };
    let value: Value = serde_json::from_str(raw)?;
    // Python also decodes legacy object/array values stored as JSON strings.
    if let Value::String(text) = &value
        && text.starts_with(['{', '['])
        && let Ok(decoded) = serde_json::from_str(text)
    {
        return Ok(decoded);
    }
    Ok(value)
}

fn decode_tags(raw: Option<&str>) -> Result<Option<Vec<String>>, StoreError> {
    let Value::Array(values) = decode_value(raw)? else {
        return Ok(None);
    };
    values
        .into_iter()
        .map(|value| {
            if let Value::String(tag) = value {
                return Ok(tag);
            }
            let value = PythonValue::from_json(&value).map_err(|_| StoreError::InvalidJson)?;
            match call_builtin(Builtin::Str, vec![value], Vec::new()) {
                Ok(PythonValue::Str(tag)) => Ok(tag.to_string()),
                _ => Err(StoreError::InvalidJson),
            }
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

macro_rules! variable_row {
    ($row:expr) => {{
        let row = $row;
        let value: Option<&str> = row.try_get(4).map_err(TransactionError::Server)?;
        let tags: Option<&str> = row.try_get(6).map_err(TransactionError::Server)?;
        Ok::<_, StoreError>(VariableRow {
            id: row.try_get(0).map_err(TransactionError::Server)?,
            name: row.try_get(1).map_err(TransactionError::Server)?,
            description: row.try_get(2).map_err(TransactionError::Server)?,
            enabled: row.try_get(3).map_err(TransactionError::Server)?,
            value: decode_value(value)?,
            source: row.try_get(5).map_err(TransactionError::Server)?,
            tags: decode_tags(tags)?,
            project_id: row.try_get(7).map_err(TransactionError::Server)?,
        })
    }};
}

pub(super) async fn list(
    txn: &Transaction<'_>,
    enabled: Option<bool>,
    project: Option<&str>,
) -> Result<Vec<VariableRow>, StoreError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM {TABLE}
         WHERE deleted_at IS NULL
           AND ($1::boolean IS NULL OR enabled = $1)
           AND ($2::text IS NULL OR project_id IS NULL OR project_id = $2::text::uuid)
         ORDER BY name"
    );
    let rows = txn.query(&sql, &[&enabled, &project]).await?;
    rows.iter().map(|row| variable_row!(row)).collect()
}

pub(super) async fn global_by_name(
    txn: &Transaction<'_>,
    name: &str,
) -> Result<Option<VariableRow>, StoreError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM {TABLE}
         WHERE name = $1 AND project_id IS NULL AND deleted_at IS NULL"
    );
    let row = txn.query_opt(&sql, &[&name]).await?;
    row.as_ref().map(|row| variable_row!(row)).transpose()
}

macro_rules! definition_row {
    ($row:expr) => {{
        let row = $row;
        let deleted: Option<&str> = row.try_get(10).map_err(TransactionError::Server)?;
        Ok::<_, StoreError>(DefinitionRow {
            variable: variable_row!(row)?,
            created_at: iso_time(row.try_get(8).map_err(TransactionError::Server)?),
            updated_at: iso_time(row.try_get(9).map_err(TransactionError::Server)?),
            deleted_at: deleted.map(iso_time),
        })
    }};
}

pub(super) async fn list_definitions(
    txn: &Transaction<'_>,
    project: Option<&str>,
    enabled: Option<bool>,
    include_deleted: bool,
) -> Result<Vec<DefinitionRow>, StoreError> {
    let sql = format!(
        "SELECT {COLUMNS}, {TIMESTAMPS} FROM {TABLE}
         WHERE ($1 OR deleted_at IS NULL)
           AND ($2::boolean IS NULL OR enabled = $2)
           AND ($3::text IS NULL OR project_id IS NULL OR project_id = $3::text::uuid)
         ORDER BY name"
    );
    let rows = txn
        .query(&sql, &[&include_deleted, &enabled, &project])
        .await?;
    rows.iter().map(|row| definition_row!(row)).collect()
}

pub(super) async fn lock_by_ref(
    txn: &Transaction<'_>,
    selector: &str,
) -> Result<VariableRow, StoreError> {
    let id = Uuid::parse_str(selector).ok().map(|id| id.to_string());
    lock_variable(txn, id.as_deref(), selector).await
}

pub(super) async fn lock_global_name(
    txn: &Transaction<'_>,
    name: &str,
) -> Result<VariableRow, StoreError> {
    lock_variable(txn, None, name).await
}

async fn lock_variable(
    txn: &Transaction<'_>,
    id: Option<&str>,
    selector: &str,
) -> Result<VariableRow, StoreError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM {TABLE}
         WHERE deleted_at IS NULL
           AND (id = $1::text::uuid OR (name = $2 AND project_id IS NULL))
         ORDER BY (id = $1::text::uuid) DESC LIMIT 1 FOR UPDATE"
    );
    let row = txn
        .query_opt(&sql, &[&id, &selector])
        .await?
        .ok_or(StoreError::NotFound)?;
    variable_row!(&row)
}

pub(super) async fn delete_locked(txn: &Transaction<'_>, id: &str) -> Result<(), StoreError> {
    let sql = format!(
        "UPDATE {TABLE}
         SET deleted_at = statement_timestamp(), updated_at = statement_timestamp()
         WHERE id = $1::text::uuid AND deleted_at IS NULL"
    );
    if txn.execute(&sql, &[&id]).await? == 0 {
        return Err(StoreError::NotFound);
    }
    touch_revision_in_pool(txn, "variables").await?;
    Ok(())
}

pub(super) async fn replace(
    txn: &Transaction<'_>,
    request: &VariableCreate,
) -> Result<DefinitionRow, StoreError> {
    txn.execute(
        "DELETE FROM session_variable_defaults WHERE id = (
             SELECT id FROM session_variable_defaults WHERE name = $1
             AND project_id IS NULL AND deleted_at IS NOT NULL
             ORDER BY deleted_at DESC, id LIMIT 1
         )",
        &[&request.name],
    )
    .await?;
    insert(txn, request).await
}

pub(super) struct VariableCreate {
    pub name: String,
    pub project_id: Option<String>,
    pub description: Option<String>,
    pub enabled: bool,
    pub value: Value,
    pub tags: Option<Vec<String>>,
}

pub(super) async fn insert(
    txn: &Transaction<'_>,
    request: &VariableCreate,
) -> Result<DefinitionRow, StoreError> {
    let value = json_column(&request.value);
    let tags = request
        .tags
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let sql = format!(
        "INSERT INTO {TABLE} (id, name, project_id, description, enabled, default_value, tags, source)
         VALUES (gen_random_uuid(), $1, $2::text::uuid, $3, $4, $5::text::jsonb, $6::text::jsonb, 'custom')
         ON CONFLICT (name, project_id) WHERE deleted_at IS NULL DO NOTHING
         RETURNING {COLUMNS}, {TIMESTAMPS}"
    );
    let row = txn
        .query_opt(
            &sql,
            &[
                &request.name,
                &request.project_id,
                &request.description,
                &request.enabled,
                &value,
                &tags,
            ],
        )
        .await?
        .ok_or(StoreError::Conflict)?;
    let row = definition_row!(&row)?;
    touch_revision_in_pool(txn, "variables").await?;
    Ok(row)
}

fn json_column(value: &Value) -> Option<String> {
    (!value.is_null()).then(|| value.to_string())
}

#[derive(Default)]
pub(super) struct VariableUpdate {
    pub value: Presence<Value>,
    pub description: Option<Option<String>>,
    pub enabled: Option<Option<bool>>,
    pub tags: Option<Option<Vec<String>>>,
    pub pin_enabled: bool,
}

impl VariableUpdate {
    pub fn is_empty(&self) -> bool {
        self.value.is_absent()
            && self.description.is_none()
            && self.enabled.is_none()
            && self.tags.is_none()
    }
}

pub(super) async fn update_locked(
    txn: &Transaction<'_>,
    id: &str,
    update: &VariableUpdate,
) -> Result<DefinitionRow, StoreError> {
    let value = match &update.value {
        Presence::Value(value) => json_column(value),
        Presence::Absent | Presence::Null => None,
    };
    let description = update.description.as_ref().and_then(Option::as_deref);
    let tags = update
        .tags
        .as_ref()
        .and_then(Option::as_ref)
        .map(serde_json::to_string)
        .transpose()?;
    let enabled = update.enabled.flatten();
    let sql = format!(
        "UPDATE {TABLE}
         SET default_value = CASE WHEN $2 THEN $3::text::jsonb ELSE default_value END,
             description = CASE WHEN $4 THEN $5 ELSE description END,
             enabled = CASE WHEN $6 THEN $7 ELSE enabled END,
             enabled_pinned = enabled_pinned OR $10,
             tags = CASE WHEN $8 THEN $9::text::jsonb ELSE tags END,
             updated_at = statement_timestamp()
         WHERE id = $1::text::uuid AND deleted_at IS NULL RETURNING {COLUMNS}, {TIMESTAMPS}"
    );
    let row = txn
        .query_one(
            &sql,
            &[
                &id,
                &!update.value.is_absent(),
                &value,
                &update.description.is_some(),
                &description,
                &update.enabled.is_some(),
                &enabled,
                &update.tags.is_some(),
                &tags,
                &update.pin_enabled,
            ],
        )
        .await?;
    let row = definition_row!(&row)?;
    touch_revision_in_pool(txn, "variables").await?;
    Ok(row)
}
