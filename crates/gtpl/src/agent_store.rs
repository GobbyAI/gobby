//! Global bundled agent rows and their one-to-one step workflows.

use std::collections::HashSet;
use std::fmt;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value};
use tokio_postgres::Row;

use crate::rule_digest::canonical_rule_json;
use crate::sync::BUNDLED_TAG;
use crate::sync::python_value::{value_repr, values_equal};
use crate::sync::revisions::{database_error, touch_revision_in_pool};
use crate::sync::rule_store::{PublishError, RegexExtractor, validate_regex_cap};
use crate::sync::store_handle::StoreHandle;

const AGENTS: &str = "agents";
const STEPS: &str = "agent_step_workflows";
const ORPHAN_TAG: &str = "sync-orphan";
const CHILD_FIELDS: &[&str] = &["steps", "step_variables", "exit_condition", "step_workflow"];

pub(crate) struct Template<'a> {
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub enabled: bool,
    pub parent: Map<String, Value>,
    pub step_workflow: Option<Value>,
}

pub(crate) enum Publication {
    Created,
    Updated,
    Skipped,
    Shadowed(String),
}

#[derive(Debug)]
pub(crate) enum StoreError {
    Database(TransactionError),
    Json(serde_json::Error),
    RegexValidation(PublishError),
    RetiredTerminalBackend,
}

impl std::error::Error for StoreError {}

impl From<TransactionError> for StoreError {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(TransactionError::Server(error)) => {
                formatter.write_str(&database_error(error))
            }
            Self::Database(error) => error.fmt(formatter),
            Self::Json(error) => write!(formatter, "Invalid agent registry JSON: {error}"),
            Self::RegexValidation(error) => error.fmt(formatter),
            Self::RetiredTerminalBackend => formatter.write_str(
                "terminal_backend is not accepted: terminal backends are not selectable; remove it from the agent definition",
            ),
        }
    }
}

struct Existing {
    id: String,
    source: String,
    description: Option<String>,
    enabled: bool,
    pinned: bool,
    deleted: bool,
    parent: Map<String, Value>,
    tags: Value,
}

impl Existing {
    fn from_row(row: Row) -> Result<Self, StoreError> {
        let parent = stored_parent(serde_json::from_str(row.get("body"))?);
        let tags = decode_tags(row.get("tags"))?;
        Ok(Self {
            id: row.get("id"),
            source: row.get("source"),
            description: row.get("description"),
            enabled: row.get("enabled"),
            pinned: row.get("enabled_pinned"),
            deleted: row.get("deleted"),
            parent,
            tags,
        })
    }

    fn managed(&self) -> bool {
        self.source == "installed" && has_tag(&self.tags, BUNDLED_TAG)
    }

    fn shadow(&self, name: &str) -> Publication {
        let state = if self.deleted { "soft-deleted " } else { "" };
        Publication::Shadowed(format!(
            "Bundled agent '{name}' is shadowed by an unmanaged {state}row \
             (source={}, project_id=None, tags={}); bundled template changes will not sync. \
             Rename or delete the row to restore sync management.",
            self.source,
            value_repr(&self.tags),
        ))
    }
}

fn has_tag(tags: &Value, tag: &str) -> bool {
    tags.as_array()
        .is_some_and(|tags| tags.iter().any(|value| value.as_str() == Some(tag)))
}

/// Python's `_stored_parent_body` on a decoded body (`storage/definitions/agents.py:124-138`):
/// the step-workflow fields belong to the child row, and a retired empty `skills` map is
/// dropped.
pub(crate) fn stored_parent(mut parent: Map<String, Value>) -> Map<String, Value> {
    for field in CHILD_FIELDS {
        parent.shift_remove(*field);
    }
    if parent
        .get("skills")
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
    {
        parent.shift_remove("skills");
    }
    parent
}

/// Python's `decode_json_list`: a JSON array's items, each a string or its Python text.
pub(crate) fn decode_tags(raw: Option<&str>) -> Result<Value, serde_json::Error> {
    let Some(raw) = raw else {
        return Ok(Value::Null);
    };
    let Value::Array(tags) = serde_json::from_str(raw)? else {
        return Ok(Value::Null);
    };
    Ok(Value::Array(
        tags.into_iter()
            .map(|tag| match tag {
                Value::String(_) => tag,
                _ => Value::String(value_repr(&tag)),
            })
            .collect(),
    ))
}

fn parent_drift(stored: &Map<String, Value>, desired: &Map<String, Value>) -> bool {
    let field_count =
        |body: &Map<String, Value>| body.len() - usize::from(body.contains_key("enabled"));
    field_count(stored) != field_count(desired)
        || stored.iter().any(|(key, value)| {
            key != "enabled"
                && !desired
                    .get(key)
                    .is_some_and(|expected| values_equal(value, expected))
        })
}

/// Match Python's oldest tombstone lookup and its latest tombstone restoration.
async fn lock_global(
    txn: &Transaction<'_>,
    name: &str,
    restoring: bool,
) -> Result<Option<Existing>, StoreError> {
    txn.query_opt(
        "SELECT id::text, source, description, enabled, enabled_pinned,
                deleted_at IS NOT NULL AS deleted, definition_json::text AS body, tags::text
         FROM agent_definitions
         WHERE name = $1 AND project_id IS NULL AND (NOT $2 OR deleted_at IS NOT NULL)
         ORDER BY CASE WHEN $2 THEN deleted_at END DESC,
                  deleted_at NULLS FIRST, id
         LIMIT 1 FOR UPDATE",
        &[&name, &restoring],
    )
    .await?
    .map(Existing::from_row)
    .transpose()
}

/// Match Python's transaction guard across global and project definitions.
/// Lock registry definition names in deterministic order for the current transaction.
pub async fn lock_agent_definition_names<'a>(
    txn: &Transaction<'_>,
    names: impl IntoIterator<Item = &'a str>,
) -> Result<(), TransactionError> {
    let mut names: Vec<_> = names.into_iter().collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let key = format!("agent_definitions:name:{name}");
        txn.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
            .await?;
    }
    Ok(())
}

pub(crate) async fn publish(
    store: StoreHandle<'_, '_>,
    template: Template<'_>,
    definition: &Value,
    extract: RegexExtractor,
) -> Result<Publication, StoreError> {
    store
        .transaction(async move |txn| reconcile(txn, template, definition, extract).await)
        .await
}

async fn reconcile(
    txn: &Transaction<'_>,
    mut template: Template<'_>,
    definition: &Value,
    extract: RegexExtractor,
) -> Result<Publication, StoreError> {
    lock_agent_definition_names(txn, [template.name]).await?;
    let mut existing = lock_global(txn, template.name, false).await?;
    let mut changed = existing.is_none();
    let mut refresh_description = false;
    if let Some(current) = &existing {
        if !current.managed() {
            return Ok(current.shadow(template.name));
        }
        // A swept row is restored directly from the template, without comparing
        // its retired stored keys. Other managed rows must pass the parent check.
        let swept = current.deleted && has_tag(&current.tags, ORPHAN_TAG);
        if !swept && current.parent.contains_key("terminal_backend") {
            return Err(StoreError::RetiredTerminalBackend);
        }
        let drift = !swept && parent_drift(&current.parent, &template.parent);
        if current.deleted {
            if !drift && !swept {
                return Ok(Publication::Skipped);
            }
            existing = lock_global(txn, template.name, true).await?;
            if let Some(restoring) = &existing
                && !restoring.managed()
            {
                return Ok(restoring.shadow(template.name));
            }
            changed = true;
            refresh_description = true;
        } else {
            changed = drift || (!current.pinned && current.enabled != template.enabled);
            refresh_description = drift;
        }
    }

    // An unchanged parent and a removed workflow leave its stored child intact.
    let reconcile_child = changed || template.step_workflow.is_some();
    if reconcile_child {
        validate_regex_cap(txn, template.name, definition, extract)
            .await
            .map_err(StoreError::RegexValidation)?;
    }

    let (id, publication) = match existing {
        None => {
            template
                .parent
                .insert("enabled".to_owned(), Value::Bool(template.enabled));
            let id = txn.query_one(
                "INSERT INTO agent_definitions (id, name, description, enabled, definition_json, tags)
                 VALUES (gen_random_uuid(), $1, $2, $3, $4::text::jsonb, jsonb_build_array($5::text))
                 RETURNING id::text",
                &[&template.name, &template.description, &template.enabled,
                  &Value::Object(template.parent).to_string(), &BUNDLED_TAG],
            ).await?.get::<_, String>(0);
            (id, Publication::Created)
        }
        Some(current) if changed => {
            let enabled = if current.pinned {
                current.enabled
            } else {
                template.enabled
            };
            let description = if refresh_description {
                template.description
            } else {
                current.description.as_deref()
            };
            template
                .parent
                .insert("enabled".to_owned(), Value::Bool(enabled));
            txn.execute(
                "UPDATE agent_definitions SET description = $2, enabled = $3,
                     definition_json = $4::text::jsonb, deleted_at = NULL,
                     tags = CASE WHEN deleted_at IS NULL THEN tags ELSE jsonb_build_array($5::text) END,
                     updated_at = clock_timestamp()
                 WHERE id = $1::text::uuid AND project_id IS NULL",
                &[&current.id, &description, &enabled, &Value::Object(template.parent).to_string(), &BUNDLED_TAG],
            ).await?;
            (current.id, Publication::Updated)
        }
        Some(current) => (current.id, Publication::Skipped),
    };
    let child_changed = if reconcile_child {
        write_child(txn, &id, template.step_workflow.as_ref()).await?
    } else {
        false
    };
    if changed || child_changed {
        touch_revision_in_pool(txn, AGENTS).await?;
    }
    if child_changed {
        touch_revision_in_pool(txn, STEPS).await?;
    }
    Ok(publication)
}

/// Writes, replaces or removes a definition's step-workflow child; true when it changed. A
/// program as a request sent it may lack `variables`, which are stored as `{}`.
pub(crate) async fn write_child(
    txn: &Transaction<'_>,
    parent_id: &str,
    workflow: Option<&Value>,
) -> Result<bool, StoreError> {
    let Some(workflow) = workflow else {
        let deleted = txn
            .execute(
                "DELETE FROM agent_step_workflows WHERE agent_definition_id = $1::text::uuid",
                &[&parent_id],
            )
            .await?;
        return Ok(deleted != 0);
    };
    let steps = workflow["steps"].to_string();
    let variables = match &workflow["variables"] {
        Value::Null => "{}".to_owned(),
        variables => variables.to_string(),
    };
    let condition = workflow["exit_condition"].as_str();
    if let Some(existing) = txn
        .query_opt(
            "SELECT steps_json::text, variables_json::text, exit_condition
         FROM agent_step_workflows WHERE agent_definition_id = $1::text::uuid FOR UPDATE",
            &[&parent_id],
        )
        .await?
    {
        if canonical_rule_json(existing.get(0))? == canonical_rule_json(&steps)?
            && canonical_rule_json(existing.get(1))? == canonical_rule_json(&variables)?
            && existing.get::<_, Option<&str>>(2) == condition
        {
            return Ok(false);
        }
        txn.execute(
            "UPDATE agent_step_workflows SET steps_json = $2::text::jsonb, variables_json = $3::text::jsonb,
                 exit_condition = $4, updated_at = clock_timestamp()
             WHERE agent_definition_id = $1::text::uuid",
            &[&parent_id, &steps, &variables, &condition],
        ).await?;
    } else {
        txn.execute(
            "INSERT INTO agent_step_workflows (id, agent_definition_id, steps_json, variables_json, exit_condition)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::jsonb, $3::text::jsonb, $4)",
            &[&parent_id, &steps, &variables, &condition],
        ).await?;
    }
    Ok(true)
}

pub(crate) async fn retire_missing(
    store: StoreHandle<'_, '_>,
    on_disk: &HashSet<String>,
) -> Result<usize, StoreError> {
    store
        .transaction(async |txn| retire_locked(txn, on_disk).await)
        .await
}

async fn retire_locked(
    txn: &Transaction<'_>,
    on_disk: &HashSet<String>,
) -> Result<usize, StoreError> {
    let rows = txn
        .query(
            "SELECT id::text, name, tags::text FROM agent_definitions
         WHERE project_id IS NULL AND source = 'installed' AND deleted_at IS NULL
           AND tags @> jsonb_build_array($1::text)
         ORDER BY id FOR UPDATE",
            &[&BUNDLED_TAG],
        )
        .await?;
    let mut orphaned = 0;
    for row in rows {
        if on_disk.contains(row.get::<_, &str>(1)) {
            continue;
        }
        let mut tags = decode_tags(row.get(2))?
            .as_array()
            .cloned()
            .unwrap_or_default();
        tags.retain(|tag| tag.as_str() != Some(ORPHAN_TAG));
        tags.push(Value::from(ORPHAN_TAG));
        txn.execute(
            "UPDATE agent_definitions
             SET deleted_at = statement_timestamp(), updated_at = statement_timestamp(),
                 tags = $2::text::jsonb
             WHERE id = $1::text::uuid AND project_id IS NULL",
            &[&row.get::<_, &str>(0), &Value::Array(tags).to_string()],
        )
        .await?;
        touch_revision_in_pool(txn, AGENTS).await?;
        orphaned += 1;
    }
    Ok(orphaned)
}
