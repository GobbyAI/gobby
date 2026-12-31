//! Transactional writers for decoded landed workflow documents.

use std::collections::BTreeSet;

use gobby_core::{
    domain_error::{DomainError, DomainErrorClass},
    postgres_pool::{Pool, Transaction, TransactionError},
};
use serde_json::{Map, Value};
use tokio_postgres::Row;

use crate::{
    agent_model::{AgentDefinitionBody, InputMode},
    agent_store::{decode_tags, stored_parent, write_child},
    definition_store::{SYNC_OWNED, WriteFailed, refuse_locked_network, widened},
    definition_writes::validation_text,
    rule_normalization::truthy,
    sync::{
        BUNDLED_TAG,
        revisions::touch_revision_in_pool,
        rule_store::{RegexExtractor, validate_regex_cap},
        variables::variable_description,
    },
};

mod rules;
pub use rules::{import_operator_rules, upsert_landed_rule_file, OperatorRuleImport};

pub use crate::agent_store::lock_agent_definition_names as lock_landed_definition_names;

const PROJECT_IMPORT_TAG: &str = "project-workflow-import";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Agent,
    Rule,
    Variable,
    Pipeline,
}

impl Kind {
    const PRECEDENCE: [Self; 4] = [Self::Agent, Self::Rule, Self::Variable, Self::Pipeline];

    fn table(self) -> &'static str {
        match self {
            Self::Agent => "agent_definitions",
            Self::Rule => "rule_definitions",
            Self::Variable => "session_variable_defaults",
            Self::Pipeline => "pipeline_definitions",
        }
    }

    fn revision(self) -> &'static str {
        match self {
            Self::Agent => "agents",
            Self::Rule => "rules",
            Self::Variable => "variables",
            Self::Pipeline => "pipelines",
        }
    }
}

struct Existing {
    id: String,
    source: String,
    tags: Option<String>,
    deleted: bool,
}

impl Existing {
    fn from_row(row: Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            id: row.try_get(0)?,
            source: row.try_get(1)?,
            tags: row.try_get(2)?,
            deleted: row.try_get(3)?,
        })
    }

    fn tags(&self) -> Result<Value, ImportError> {
        decode_tags(self.tags.as_deref()).map_err(ImportError::internal)
    }
}

struct ImportError(DomainError);

impl ImportError {
    fn validation(message: impl Into<String>) -> Self {
        Self(DomainError::new(DomainErrorClass::Validation, message))
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self(DomainError::new(DomainErrorClass::Conflict, message))
    }

    fn internal(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(DomainError::internal(error))
    }
}

impl From<TransactionError> for ImportError {
    fn from(error: TransactionError) -> Self {
        Self::internal(error)
    }
}

impl From<tokio_postgres::Error> for ImportError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::internal(error)
    }
}

fn document(value: &Value) -> Result<&Map<String, Value>, ImportError> {
    value
        .as_object()
        .ok_or_else(|| ImportError::validation("Workflow definition must be an object"))
}

fn definition_name(value: Option<&Value>) -> Result<&str, ImportError> {
    value
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| ImportError::validation("Workflow definition requires a name"))
}

fn has_tag(tags: &Value, tag: &str) -> bool {
    tags.as_array()
        .is_some_and(|tags| tags.iter().any(|value| value.as_str() == Some(tag)))
}

fn bundled(source: &str, tags: &Value) -> bool {
    matches!(source, "gobby" | "template") || has_tag(tags, BUNDLED_TAG)
}

fn push_tag(tags: &mut Vec<Value>, tag: &str) {
    if !tags.iter().any(|value| value.as_str() == Some(tag)) {
        tags.push(Value::from(tag));
    }
}

fn mark_exact_project(
    project_id: Option<&str>,
    existing: Option<&Existing>,
) -> Result<Option<String>, ImportError> {
    let tags = existing
        .map(Existing::tags)
        .transpose()?
        .unwrap_or(Value::Null);
    if project_id.is_none()
        || existing.is_some_and(|row| row.source != "installed" || bundled(&row.source, &tags))
    {
        return Ok(existing.and_then(|row| row.tags.clone()));
    }
    let mut tags = match tags {
        Value::Array(tags) => tags,
        _ => Vec::new(),
    };
    push_tag(&mut tags, PROJECT_IMPORT_TAG);
    Ok(Some(Value::Array(tags).to_string()))
}

fn explicit_override(value: Option<&Value>) -> bool {
    value.and_then(Value::as_bool) == Some(true)
}

async fn lock_existing(
    txn: &Transaction<'_>,
    kind: Kind,
    project_id: Option<&str>,
    name: &str,
    include_deleted: bool,
) -> Result<Option<Existing>, ImportError> {
    let sql = format!(
        "SELECT id::text, source, tags::text, deleted_at IS NOT NULL FROM {}
         WHERE name = $1 AND project_id IS NOT DISTINCT FROM $2::text::uuid
           AND ($3 OR deleted_at IS NULL)
         ORDER BY deleted_at DESC NULLS FIRST, id LIMIT 1 FOR UPDATE",
        kind.table()
    );
    let row = txn
        .query_opt(&sql, &[&name, &project_id, &include_deleted])
        .await?;
    Ok(row.map(Existing::from_row).transpose()?)
}

async fn check_global_bundle(
    txn: &Transaction<'_>,
    kind: Kind,
    name: &str,
    requested: bool,
) -> Result<bool, ImportError> {
    let Some(row) = lock_existing(txn, kind, None, name, false).await? else {
        return Ok(false);
    };
    let is_bundle = bundled(&row.source, &row.tags()?);
    if is_bundle && !requested {
        return Err(ImportError::conflict(format!(
            "Workflow definition '{name}' conflicts with a bundled template. Add override: true to make the override explicit."
        )));
    }
    Ok(is_bundle)
}

async fn check_kind(
    txn: &Transaction<'_>,
    expected: Kind,
    project_id: Option<&str>,
    name: &str,
) -> Result<(), ImportError> {
    for kind in Kind::PRECEDENCE {
        let sql = format!(
            "SELECT id FROM {} WHERE name = $1 AND deleted_at IS NULL
             AND (project_id IS NULL OR project_id = $2::text::uuid)
             ORDER BY project_id NULLS LAST LIMIT 1 FOR UPDATE",
            kind.table()
        );
        if txn.query_opt(&sql, &[&name, &project_id]).await?.is_some() {
            return if kind == expected {
                Ok(())
            } else {
                Err(ImportError::conflict(format!(
                    "Workflow definition '{name}' is already registered as a different kind"
                )))
            };
        }
    }
    Ok(())
}

/// Import an agent into its exact landed scope.
pub async fn upsert_landed_agent(
    pool: &Pool,
    project_id: Option<&str>,
    body: Value,
    extract: RegexExtractor,
) -> Result<(), DomainError> {
    import_agent(pool, project_id, body, extract)
        .await
        .map_err(|error| error.0)
}

async fn import_agent(
    pool: &Pool,
    project_id: Option<&str>,
    body: Value,
    extract: RegexExtractor,
) -> Result<(), ImportError> {
    pool.transaction(None, async |txn| {
        validate_regex_cap(txn, definition_name(body.get("name"))?, &body, extract).await?;
        let override_requested = explicit_override(body.get("override"));
        let model = AgentDefinitionBody::validate(body, InputMode::IgnoreExtras).map_err(|issues| {
            ImportError::validation(validation_text("AgentDefinitionBody", &issues))
        })?;
        let normalized = model.normalized();
        let name = definition_name(normalized.get("name"))?;
        let description = normalized["description"].as_str();
        let enabled = normalized["enabled"].as_bool().unwrap_or(true);
        let workflow = normalized.get("step_workflow").filter(|value| !value.is_null());
        let mut parent = stored_parent(document(normalized)?.clone());
        parent.insert("enabled".to_owned(), Value::Bool(enabled));
        if widened(&parent) {
            return Err(ImportError::validation(SYNC_OWNED));
        }
        let parent = Value::Object(parent).to_string();
        lock_landed_definition_names(txn, [name]).await?;
        check_global_bundle(txn, Kind::Agent, name, override_requested).await?;
        check_kind(txn, Kind::Agent, project_id, name).await?;
        let exact = lock_existing(txn, Kind::Agent, project_id, name, false).await?;
        let tags = mark_exact_project(project_id, exact.as_ref())?;
        let (id, changed) = if let Some(row) = exact {
            refuse_locked_network(txn, &row.id).await.map_err(|error| match error {
                WriteFailed::Invalid(message) => ImportError::validation(message),
                _ => ImportError(DomainError::new(DomainErrorClass::Internal, "Agent definition write failed")),
            })?;
            let changed = txn.execute(
                "UPDATE agent_definitions SET description = $2, enabled = $3,
                     definition_json = $4::text::jsonb, tags = $5::text::jsonb, updated_at = clock_timestamp()
                 WHERE id = $1::text::uuid AND
                    (description, enabled, definition_json, tags) IS DISTINCT FROM ($2, $3, $4::text::jsonb, $5::text::jsonb)",
                &[&row.id, &description, &enabled, &parent, &tags],
            ).await? != 0;
            (row.id, changed)
        } else {
            let id = txn.query_one(
                "INSERT INTO agent_definitions
                     (id, project_id, name, description, enabled, definition_json, source, tags)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, $4, $5::text::jsonb, 'installed', $6::text::jsonb)
                 RETURNING id::text",
                &[&project_id, &name, &description, &enabled, &parent, &tags],
            ).await?.try_get(0)?;
            (id, true)
        };
        let child_changed = write_child(txn, &id, workflow).await.map_err(ImportError::internal)?;
        if changed || child_changed {
            touch_revision_in_pool(txn, Kind::Agent.revision()).await?;
        }
        if child_changed {
            touch_revision_in_pool(txn, "agent_step_workflows").await?;
        }
        Ok(())
    }).await
}

/// Import a session variable default into its exact landed scope.
pub async fn upsert_landed_variable(
    pool: &Pool,
    project_id: Option<&str>,
    body: Value,
    extract: RegexExtractor,
) -> Result<(), DomainError> {
    import_variable(pool, project_id, body, extract)
        .await
        .map_err(|error| error.0)
}

async fn import_variable(
    pool: &Pool,
    project_id: Option<&str>,
    body: Value,
    extract: RegexExtractor,
) -> Result<(), ImportError> {
    let entry = document(&body)?;
    let name = definition_name(
        entry
            .get("variable")
            .filter(|value| truthy(Some(value)))
            .or_else(|| entry.get("name")),
    )?;
    let description = variable_description(entry).map_err(ImportError::validation)?;
    let enabled = entry.get("enabled").is_none_or(|value| truthy(Some(value)));
    let value = entry
        .get("value")
        .filter(|value| !value.is_null())
        .map(Value::to_string);
    let override_requested = explicit_override(entry.get("override"));
    pool.transaction(None, async |txn| {
        validate_regex_cap(txn, name, &body, extract).await?;
        lock_landed_definition_names(txn, [name]).await?;
        check_global_bundle(txn, Kind::Variable, name, override_requested).await?;
        check_kind(txn, Kind::Variable, project_id, name).await?;
        let exact = lock_existing(txn, Kind::Variable, project_id, name, false).await?;
        let tags = mark_exact_project(project_id, exact.as_ref())?;
        let changed = if let Some(row) = exact {
            txn.execute(
                "UPDATE session_variable_defaults
                 SET description = $2, enabled = $3, default_value = $4::text::jsonb,
                     tags = $5::text::jsonb, updated_at = clock_timestamp()
                 WHERE id = $1::text::uuid AND
                    (description, enabled, default_value, tags) IS DISTINCT FROM ($2, $3, $4::text::jsonb, $5::text::jsonb)",
                &[&row.id, &description, &enabled, &value, &tags],
            ).await?
        } else {
            txn.execute(
                "INSERT INTO session_variable_defaults
                     (id, project_id, name, description, enabled, default_value, source, tags)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, $4, $5::text::jsonb, 'installed', $6::text::jsonb)",
                &[&project_id, &name, &description, &enabled, &value, &tags],
            ).await?
        };
        if changed != 0 {
            touch_revision_in_pool(txn, Kind::Variable.revision()).await?;
        }
        Ok(())
    }).await
}

/// Retire project agent rows absent from an authoritative file inventory.
pub async fn retire_landed_agents(
    pool: &Pool,
    project_id: &str,
    on_disk: &BTreeSet<String>,
) -> Result<u64, DomainError> {
    retire(pool, Kind::Agent, project_id, on_disk)
        .await
        .map_err(|error| error.0)
}

/// Retire project variable rows absent from an authoritative file inventory.
pub async fn retire_landed_variables(
    pool: &Pool,
    project_id: &str,
    on_disk: &BTreeSet<String>,
) -> Result<u64, DomainError> {
    retire(pool, Kind::Variable, project_id, on_disk)
        .await
        .map_err(|error| error.0)
}

/// Retire project rule rows absent from an authoritative file inventory.
pub async fn retire_landed_rules(
    pool: &Pool,
    project_id: &str,
    on_disk: &BTreeSet<String>,
) -> Result<u64, DomainError> {
    retire(pool, Kind::Rule, project_id, on_disk)
        .await
        .map_err(|error| error.0)
}

async fn retire(
    pool: &Pool,
    kind: Kind,
    project_id: &str,
    on_disk: &BTreeSet<String>,
) -> Result<u64, ImportError> {
    let table = kind.table();
    let owned = "project_id = $1::text::uuid AND deleted_at IS NULL AND source = 'installed'
        AND tags @> jsonb_build_array($2::text) AND NOT tags @> jsonb_build_array($3::text)";
    pool.transaction(None, async |txn| {
        let candidates = txn.query(
            &format!("SELECT name, id::text, updated_at::text FROM {table} WHERE {owned}"),
            &[&project_id, &PROJECT_IMPORT_TAG, &BUNDLED_TAG],
        ).await?;
        let mut absent = Vec::new();
        let mut ids = Vec::new();
        let mut timestamps = Vec::new();
        for row in &candidates {
            let name: &str = row.try_get(0)?;
            if !on_disk.contains(name) {
                absent.push(name);
                ids.push(row.try_get::<_, &str>(1)?);
                timestamps.push(row.try_get::<_, &str>(2)?);
            }
        }
        if absent.is_empty() {
            return Ok(0);
        }
        lock_landed_definition_names(txn, absent.iter().copied()).await?;
        let changed = txn.execute(
            &format!("UPDATE {table} SET deleted_at = clock_timestamp(), updated_at = clock_timestamp()
                      WHERE {owned} AND EXISTS (
                          SELECT 1 FROM unnest($4::text[], $5::text[]) AS candidate(id, stamp)
                          WHERE {table}.id = candidate.id::uuid
                            AND {table}.updated_at::text = candidate.stamp
                      )"),
            &[&project_id, &PROJECT_IMPORT_TAG, &BUNDLED_TAG, &ids, &timestamps],
        ).await?;
        if changed != 0 {
            touch_revision_in_pool(txn, kind.revision()).await?;
        }
        Ok(changed)
    }).await
}
