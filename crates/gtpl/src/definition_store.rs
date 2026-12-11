//! The stored agent-definition rows the read routes serve, read as Python's
//! `AgentDefinitionManager` reads them (`storage/definitions/agents.py:46-57,258-283,
//! 395-410,563-586`).
//!
//! Each row is selected with its step-workflow child, its body is decoded as
//! `AgentDefinitionRow.from_row` decodes it, and the child is read back into the body. A
//! project is compared as a UUID inside the query, so a project that is not one fails the
//! query, as Python's does.

use chrono::NaiveDateTime;
use gobby_core::postgres_pool::{Pool, PoolError};
use serde_json::{Map, Value, json};
use tokio_postgres::Row;

use crate::agent_model::format_deleted_at;
use crate::agent_store::{decode_tags, stored_parent};

/// Python's `_SELECT_HYDRATED` (`agents.py:46-57`). Every JSON column is read as its text,
/// and the deletion time as UTC at microsecond precision, whatever the session's settings.
const SELECT_HYDRATED: &str = "SELECT a.id::text AS id, a.name, a.enabled, \
     a.definition_json::text AS definition_json, a.source, a.tags::text AS tags, \
     to_char(a.deleted_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US') AS deleted_at, \
     w.id IS NOT NULL AS has_step_workflow, \
     w.steps_json::text AS child_steps_json, \
     w.variables_json::text AS child_variables_json, \
     w.exit_condition AS child_exit_condition \
     FROM agent_definitions a \
     LEFT JOIN agent_step_workflows w ON w.agent_definition_id = a.id";

/// The format [`SELECT_HYDRATED`] gives a deletion time in.
const DELETED_AT: &str = "%Y-%m-%dT%H:%M:%S%.6f";

/// A read that failed in the pool, the database or a column's decoding. Python answers
/// every such failure with its catch-all 500.
#[derive(Debug)]
pub(crate) struct ReadFailed;

impl From<PoolError> for ReadFailed {
    fn from(_: PoolError) -> Self {
        Self
    }
}

impl From<tokio_postgres::Error> for ReadFailed {
    fn from(_: tokio_postgres::Error) -> Self {
        Self
    }
}

/// One stored definition row, as `AgentDefinitionRow` holds the fields the routes read.
pub(crate) struct StoredRow {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub source: String,
    /// The stored parent body with its step workflow read back into it.
    pub body: Map<String, Value>,
    pub tags: Option<Vec<String>>,
    /// Python's ISO presentation of the deletion time.
    pub deleted_at: Option<String>,
}

impl StoredRow {
    /// `AgentDefinitionRow.from_row` (`agents.py:258-283`): a body that is not a JSON object
    /// reads as an empty one, and a child row adds its step workflow.
    fn from_row(row: &Row) -> Result<Self, ReadFailed> {
        let raw: Option<String> = row.try_get("definition_json")?;
        let mut body = stored_parent(raw.as_deref().and_then(object).unwrap_or_default());
        if row.try_get::<_, bool>("has_step_workflow")? {
            let variables: Option<String> = row.try_get("child_variables_json")?;
            let steps: Option<String> = row.try_get("child_steps_json")?;
            let exit_condition: Option<String> = row.try_get("child_exit_condition")?;
            let steps = match steps.as_deref().map(serde_json::from_str::<Value>) {
                Some(Ok(Value::Array(steps))) => steps,
                _ => Vec::new(),
            };
            body.insert(
                "step_workflow".to_owned(),
                json!({
                    "variables": variables.as_deref().and_then(object).unwrap_or_default(),
                    "exit_condition": exit_condition,
                    "steps": steps,
                }),
            );
        }
        let tags: Option<String> = row.try_get("tags")?;
        let tags = match decode_tags(tags.as_deref()).map_err(|_| ReadFailed)? {
            Value::Array(tags) => Some(
                tags.into_iter()
                    .filter_map(|tag| match tag {
                        Value::String(tag) => Some(tag),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        };
        let deleted_at: Option<String> = row.try_get("deleted_at")?;
        let deleted_at = deleted_at
            .map(|at| {
                NaiveDateTime::parse_from_str(&at, DELETED_AT)
                    .map(|at| format_deleted_at(&at.and_utc()))
                    .map_err(|_| ReadFailed)
            })
            .transpose()?;
        let source: Option<String> = row.try_get("source")?;
        Ok(Self {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            enabled: row.try_get::<_, Option<bool>>("enabled")?.unwrap_or(false),
            source: source
                .filter(|source| !source.is_empty())
                .unwrap_or_else(|| "installed".to_owned()),
            body,
            tags,
            deleted_at,
        })
    }
}

/// Python's `decode_json_object`: the object a JSON text holds, or `None`.
fn object(raw: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str(raw) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// `list_all` (`agents.py:563-586`): every row, or a project's rows and the global ones, in
/// name order; a deleted row only on request.
pub(crate) async fn list_all(
    pool: &Pool,
    project_id: Option<&str>,
    include_deleted: bool,
) -> Result<Vec<StoredRow>, ReadFailed> {
    let mut conditions = Vec::new();
    if !include_deleted {
        conditions.push("a.deleted_at IS NULL");
    }
    if project_id.is_some() {
        conditions.push("(a.project_id = $1::text::uuid OR a.project_id IS NULL)");
    }
    let filter = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };
    let sql = format!("{SELECT_HYDRATED}{filter} ORDER BY a.name");
    let client = pool.get().await?;
    let rows = match project_id {
        Some(project_id) => client.query(&sql, &[&project_id]).await?,
        None => client.query(&sql, &[]).await?,
    };
    rows.iter().map(StoredRow::from_row).collect()
}

/// `get_by_name` (`agents.py:395-410`): the live row of `name`, a project's row ahead of the
/// global one. With no project only a global row matches.
pub(crate) async fn get_by_name(
    pool: &Pool,
    name: &str,
    project_id: Option<&str>,
) -> Result<Option<StoredRow>, ReadFailed> {
    let sql = format!(
        "{SELECT_HYDRATED} WHERE a.name = $1 \
         AND (a.project_id = $2::text::uuid OR a.project_id IS NULL) \
         AND a.deleted_at IS NULL ORDER BY a.project_id IS NULL LIMIT 1"
    );
    let client = pool.get().await?;
    let row = client.query_opt(&sql, &[&name, &project_id]).await?;
    row.as_ref().map(StoredRow::from_row).transpose()
}
