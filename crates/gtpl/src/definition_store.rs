//! The stored agent-definition rows the routes serve and write, read and written as Python's
//! `AgentDefinitionManager` does (`storage/definitions/agents.py:46-57,141-175,258-300,
//! 395-410,493-540,563-586,641-718`).
//!
//! Each row is selected with its step-workflow child, its body is decoded as
//! `AgentDefinitionRow.from_row` decodes it, and the child is read back into the body. A
//! project or id is compared as a UUID inside the query, so one that is not a UUID fails the
//! query, as Python's does. Every accepted write advances the `agents` definition revision in
//! its own transaction.

use std::fmt;

use chrono::NaiveDateTime;
use gobby_core::json::{self as python_json, Json};
use gobby_core::postgres_pool::{Pool, PoolError, Transaction, TransactionError};
use serde_json::{Map, Value, json};
use tokio_postgres::Row;

use crate::agent_identity::AgentDefinitionIdentity;
use crate::agent_model::format_deleted_at;
use crate::agent_store::{StoreError, decode_tags, stored_parent, write_child};
use crate::sync::python_value::value_repr;
use crate::sync::revisions::touch_revision_in_pool;

/// Python's `_SELECT_HYDRATED` (`agents.py:46-57`). Every JSON column is read as its text,
/// and each time as UTC at microsecond precision, whatever the session's settings.
const SELECT_HYDRATED: &str = "SELECT a.id::text AS id, a.project_id::text AS project_id, \
     a.name, a.description, a.enabled, a.enabled_pinned, \
     a.definition_json::text AS definition_json, a.source, a.tags::text AS tags, \
     to_char(a.deleted_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US') AS deleted_at, \
     to_char(a.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US') AS created_at, \
     to_char(a.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US') AS updated_at, \
     w.id::text AS step_workflow_id, \
     w.steps_json::text AS child_steps_json, \
     w.variables_json::text AS child_variables_json, \
     w.exit_condition AS child_exit_condition \
     FROM agent_definitions a \
     LEFT JOIN agent_step_workflows w ON w.agent_definition_id = a.id";

/// The format [`SELECT_HYDRATED`] gives a time in.
const STORED_AT: &str = "%Y-%m-%dT%H:%M:%S%.6f";

/// The revision domains an agent write advances.
const AGENTS: &str = "agents";
const STEPS: &str = "agent_step_workflows";

/// The tag the bundled-template sweep marks a row it deleted with.
const ORPHAN_TAG: &str = "sync-orphan";

/// Python's `_WHAT`, the noun its errors name a row by.
const WHAT: &str = "Agent definition";

/// Python's refusal of a write that brings in or touches a widened `network`.
pub(crate) const SYNC_OWNED: &str = "network is sync-owned";

/// A read that failed in the pool, the database or a column's decoding. Python answers
/// every such failure with its catch-all 500.
#[derive(Debug)]
pub struct ReadFailed;

impl fmt::Display for ReadFailed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("agent definition read failed")
    }
}

impl std::error::Error for ReadFailed {}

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

/// One stored definition row, as `AgentDefinitionRow` holds it.
pub(crate) struct StoredRow {
    pub id: String,
    pub project_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub enabled_pinned: bool,
    pub source: String,
    /// The stored parent body with its step workflow read back into it.
    pub body: Map<String, Value>,
    pub tags: Option<Vec<String>>,
    /// Python's ISO presentation of each time.
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub deleted_at: Option<String>,
    pub step_workflow_id: Option<String>,
}

impl StoredRow {
    /// `AgentDefinitionRow.from_row` (`agents.py:258-283`): a body that is not a JSON object
    /// reads as an empty one, and a child row adds its step workflow.
    fn from_row(row: &Row) -> Result<Self, ReadFailed> {
        let raw: Option<String> = row.try_get("definition_json")?;
        let mut body = stored_parent(raw.as_deref().and_then(object).unwrap_or_default());
        let step_workflow_id: Option<String> = row.try_get("step_workflow_id")?;
        if step_workflow_id.is_some() {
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
        let source: Option<String> = row.try_get("source")?;
        Ok(Self {
            id: row.try_get("id")?,
            project_id: row.try_get("project_id")?,
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            enabled: row.try_get::<_, Option<bool>>("enabled")?.unwrap_or(false),
            enabled_pinned: row
                .try_get::<_, Option<bool>>("enabled_pinned")?
                .unwrap_or(false),
            source: source
                .filter(|source| !source.is_empty())
                .unwrap_or_else(|| "installed".to_owned()),
            body,
            tags,
            created_at: stored_at(row.try_get("created_at")?)?,
            updated_at: stored_at(row.try_get("updated_at")?)?,
            deleted_at: stored_at(row.try_get("deleted_at")?)?,
            step_workflow_id,
        })
    }

    /// `AgentDefinitionRow.to_dict` (`agents.py:285-300`), with the body as `json.dumps`
    /// writes it.
    pub(crate) fn to_dict(&self) -> Result<Value, ReadFailed> {
        let body = Json::from(&Value::Object(self.body.clone()));
        let definition_json =
            python_json::dumps(&body, python_json::PYTHON).map_err(|_| ReadFailed)?;
        Ok(json!({
            "id": self.id,
            "project_id": self.project_id,
            "name": self.name,
            "description": self.description,
            "enabled": self.enabled,
            "enabled_pinned": self.enabled_pinned,
            "definition_json": definition_json,
            "source": self.source,
            "tags": self.tags,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
            "deleted_at": self.deleted_at,
            "step_workflow_id": self.step_workflow_id,
        }))
    }
}

/// A time [`SELECT_HYDRATED`] read, in Python's ISO presentation.
fn stored_at(raw: Option<String>) -> Result<Option<String>, ReadFailed> {
    raw.map(|at| {
        NaiveDateTime::parse_from_str(&at, STORED_AT)
            .map(|at| format_deleted_at(&at.and_utc()))
            .map_err(|_| ReadFailed)
    })
    .transpose()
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

/// The stored effective agent and its inline step workflow, if any.
pub struct EffectiveAgentDefinition {
    pub identity: AgentDefinitionIdentity,
    pub enabled: bool,
    pub body: Map<String, Value>,
}

/// Read the live agent named by the caller in the verified project or its global fallback.
/// A disabled project row still wins. The body includes only the selected row's inline steps.
pub async fn read_effective_agent_definition(
    pool: &Pool,
    name: &str,
    verified_project_id: &str,
) -> Result<Option<EffectiveAgentDefinition>, ReadFailed> {
    Ok(get_by_name(pool, name, Some(verified_project_id))
        .await?
        .map(|row| EffectiveAgentDefinition {
            identity: AgentDefinitionIdentity {
                id: row.id,
                name: row.name,
                project_id: row.project_id,
                step_workflow_id: row.step_workflow_id,
            },
            enabled: row.enabled,
            body: row.body,
        }))
}

/// A write Python refuses or fails, by the exception it raises; each route maps them to its
/// own status codes.
#[derive(Debug)]
pub(crate) enum WriteFailed {
    /// `DefinitionNameConflictError`.
    Conflict(String),
    /// A `ValueError`.
    Invalid(String),
    /// `DefinitionNotFoundError`.
    NotFound(String),
    /// Anything else: the pool, the database or a column.
    Failed,
}

impl From<TransactionError> for WriteFailed {
    fn from(_: TransactionError) -> Self {
        Self::Failed
    }
}

impl From<tokio_postgres::Error> for WriteFailed {
    fn from(_: tokio_postgres::Error) -> Self {
        Self::Failed
    }
}

impl From<ReadFailed> for WriteFailed {
    fn from(_: ReadFailed) -> Self {
        Self::Failed
    }
}

impl From<StoreError> for WriteFailed {
    fn from(_: StoreError) -> Self {
        Self::Failed
    }
}

/// A row a create or an import writes: the validated body's `model_dump(mode="json")` and
/// the row columns Python passes beside it.
pub(crate) struct NewRow {
    pub name: String,
    pub project_id: Option<String>,
    pub description: Option<String>,
    pub enabled: bool,
    pub tags: Option<Vec<String>>,
    pub dumped: Map<String, Value>,
}

/// `upsert_with_steps(..., create_only=True)` (`agents.py:641-718`): refuse a widened
/// `network` coming in, then, under the live row's lock, one already holding the name in the
/// row's scope; else insert the row and its step workflow. Returns the row as `get` reads it.
pub(crate) async fn create_only(pool: &Pool, row: NewRow) -> Result<StoredRow, WriteFailed> {
    let NewRow {
        name,
        project_id,
        description,
        enabled,
        tags,
        mut dumped,
    } = row;
    let step_workflow = dumped
        .shift_remove("step_workflow")
        .filter(|workflow| !workflow.is_null());
    // `_with_enabled(_parent_body(...))` (`agents.py:141-143`).
    let mut parent = stored_parent(dumped);
    parent.insert("enabled".to_owned(), Value::Bool(enabled));
    if widened(&parent) {
        return Err(WriteFailed::Invalid(SYNC_OWNED.to_owned()));
    }
    let body = Value::Object(parent).to_string();
    let tags = tags.map(|tags| Value::from(tags).to_string());
    pool.transaction(None, async |txn| {
        // `_find_live` (`agents.py:164-175`).
        let existing = txn
            .query_opt(
                "SELECT id::text FROM agent_definitions WHERE name = $1 \
                 AND project_id IS NOT DISTINCT FROM $2::text::uuid AND deleted_at IS NULL \
                 FOR UPDATE",
                &[&name, &project_id],
            )
            .await?;
        if let Some(existing) = existing {
            let id: String = existing.try_get(0)?;
            refuse_locked_network(txn, &id).await?;
            let scope = match &project_id {
                None => "global".to_owned(),
                Some(project_id) => format!("project {project_id}"),
            };
            let name = value_repr(&Value::String(name.clone()));
            return Err(WriteFailed::Conflict(format!(
                "{WHAT} {name} already exists in {scope}"
            )));
        }
        let id: String = txn
            .query_one(
                "INSERT INTO agent_definitions (id, project_id, name, description, enabled, \
                     enabled_pinned, definition_json, source, tags, created_at, updated_at) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, $4, false, $5::text::jsonb, \
                     'installed', $6::text::jsonb, statement_timestamp(), statement_timestamp()) \
                 RETURNING id::text",
                &[&project_id, &name, &description, &enabled, &body, &tags],
            )
            .await?
            .try_get(0)?;
        let child_written = write_child(txn, &id, step_workflow.as_ref()).await?;
        touch_revision_in_pool(txn, AGENTS).await?;
        if child_written {
            touch_revision_in_pool(txn, STEPS).await?;
        }
        hydrated(txn, &id).await
    })
    .await
}

/// `delete` (`agents.py:493-520`): soft-delete the live row and drop the sweep's orphan
/// marker from its tags, so a deliberate deletion stays sticky. False for no live row.
pub(crate) async fn delete(pool: &Pool, id: &str) -> Result<bool, WriteFailed> {
    pool.transaction(None, async |txn| {
        let Some(current) = txn
            .query_opt(
                "SELECT tags::text FROM agent_definitions \
                 WHERE id = $1::text::uuid AND deleted_at IS NULL FOR UPDATE",
                &[&id],
            )
            .await?
        else {
            return Ok(false);
        };
        // `soft_delete_definition` (`_shared.py:336-349`): one time for both columns.
        let deleted = txn
            .execute(
                "UPDATE agent_definitions \
                 SET deleted_at = statement_timestamp(), updated_at = statement_timestamp() \
                 WHERE id = $1::text::uuid AND deleted_at IS NULL",
                &[&id],
            )
            .await?
            > 0;
        if deleted {
            let raw: Option<String> = current.try_get(0)?;
            let tags = match decode_tags(raw.as_deref()).map_err(|_| WriteFailed::Failed)? {
                Value::Array(tags) => tags,
                _ => Vec::new(),
            };
            let desired: Vec<Value> = tags
                .iter()
                .filter(|tag| tag.as_str() != Some(ORPHAN_TAG))
                .cloned()
                .collect();
            if desired != tags {
                txn.execute(
                    "UPDATE agent_definitions SET tags = $2::text::jsonb \
                     WHERE id = $1::text::uuid",
                    &[&id, &Value::Array(desired).to_string()],
                )
                .await?;
            }
            touch_revision_in_pool(txn, AGENTS).await?;
        }
        Ok(deleted)
    })
    .await
}

/// `restore` (`agents.py:535-540`, `_shared.py:363-399`): refuse a row with a widened
/// `network`, then revive the deleted row unless a live row holds its name in its scope.
pub(crate) async fn restore(pool: &Pool, id: &str) -> Result<StoredRow, WriteFailed> {
    pool.transaction(None, async |txn| {
        refuse_locked_network(txn, id).await?;
        let Some(current) = txn
            .query_opt(
                "SELECT name, project_id::text FROM agent_definitions \
                 WHERE id = $1::text::uuid AND deleted_at IS NOT NULL",
                &[&id],
            )
            .await?
        else {
            return Err(WriteFailed::NotFound(format!(
                "{WHAT} {id} not found or not deleted"
            )));
        };
        let name: String = current.try_get(0)?;
        let project_id: Option<String> = current.try_get(1)?;
        // `assert_live_name_free` (`_shared.py:162-198`).
        let taken = txn
            .query_opt(
                "SELECT 1 FROM agent_definitions WHERE name = $1 AND deleted_at IS NULL \
                 AND project_id IS NOT DISTINCT FROM $2::text::uuid AND id <> $3::text::uuid",
                &[&name, &project_id, &id],
            )
            .await?
            .is_some();
        if taken {
            let scope = match &project_id {
                None => "global".to_owned(),
                Some(project_id) => format!("project {project_id}"),
            };
            let name = value_repr(&Value::String(name));
            return Err(WriteFailed::Conflict(format!(
                "{WHAT} {name} already exists in {scope}"
            )));
        }
        txn.execute(
            "UPDATE agent_definitions SET deleted_at = NULL, updated_at = statement_timestamp() \
             WHERE id = $1::text::uuid",
            &[&id],
        )
        .await?;
        touch_revision_in_pool(txn, AGENTS).await?;
        hydrated(txn, id).await
    })
    .await
}

/// `_refuse_locked_network` (`agents.py:83-90`): lock the row, live or deleted, and refuse
/// the write when its stored `network` is widened.
async fn refuse_locked_network(txn: &Transaction<'_>, id: &str) -> Result<(), WriteFailed> {
    let row = txn
        .query_opt(
            "SELECT definition_json::text FROM agent_definitions \
             WHERE id = $1::text::uuid FOR UPDATE",
            &[&id],
        )
        .await?;
    if let Some(row) = row {
        let raw: Option<String> = row.try_get(0)?;
        if raw
            .as_deref()
            .and_then(object)
            .is_some_and(|body| widened(&body))
        {
            return Err(WriteFailed::Invalid(SYNC_OWNED.to_owned()));
        }
    }
    Ok(())
}

/// Python's `body.get("network", "none") != "none"` (`agents.py:70-80`).
fn widened(body: &Map<String, Value>) -> bool {
    body.get("network")
        .is_some_and(|network| network.as_str() != Some("none"))
}

/// The row `id` as Python's `get` reads it, inside the write's transaction.
async fn hydrated(txn: &Transaction<'_>, id: &str) -> Result<StoredRow, WriteFailed> {
    let sql = format!("{SELECT_HYDRATED} WHERE a.id = $1::text::uuid");
    let row = txn.query_one(&sql, &[&id]).await?;
    Ok(StoredRow::from_row(&row)?)
}
