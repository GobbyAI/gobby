//! Pipeline definition rows and storage operations.

#[path = "import/write.rs"]
pub(crate) mod landed_import;
mod mutations;

pub use mutations::DefinitionPatch;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_runtime::{json as python_json, pystr};
use gobby_templates::sync::rules::{PublishError, touch_revision_in_pool, validate_regex_cap};
use gobby_workflows::condition::regex_specs::cap_patterns;
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::executor::{BoxFuture, PipelineLoader};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefinitionSource {
    Installed,
    Custom,
    Project,
}

impl DefinitionSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Custom => "custom",
            Self::Project => "project",
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct PipelineDefinitionRow {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub enabled_pinned: bool,
    pub version: String,
    pub definition_json: Value,
    pub canvas_json: Option<Value>,
    pub source: DefinitionSource,
    pub tags: Option<Vec<String>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

impl PipelineDefinitionRow {
    fn from_row(row: &Row) -> Result<Self, DomainError> {
        let definition = row
            .try_get("definition_json")
            .map_err(DomainError::internal)?;
        let canvas = row.try_get("canvas_json").map_err(DomainError::internal)?;
        let tags = row.try_get("tags").map_err(DomainError::internal)?;
        let source: &str = row.try_get("source").map_err(DomainError::internal)?;
        let source = match source {
            "installed" => DefinitionSource::Installed,
            "custom" => DefinitionSource::Custom,
            "project" => DefinitionSource::Project,
            _ => {
                return Err(DomainError::new(
                    DomainErrorClass::Internal,
                    "Invalid stored pipeline source",
                ));
            }
        };
        Ok(Self {
            id: row.try_get("id").map_err(DomainError::internal)?,
            project_id: row.try_get("project_id").map_err(DomainError::internal)?,
            name: row.try_get("name").map_err(DomainError::internal)?,
            description: row.try_get("description").map_err(DomainError::internal)?,
            enabled: row.try_get("enabled").map_err(DomainError::internal)?,
            enabled_pinned: row
                .try_get("enabled_pinned")
                .map_err(DomainError::internal)?,
            version: row.try_get("version").map_err(DomainError::internal)?,
            definition_json: decode_stored_json(Some(definition))
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({})),
            canvas_json: decode_stored_json(canvas).filter(Value::is_object),
            source,
            tags: decode_stored_json(tags).and_then(|value| match value {
                Value::Array(tags) => Some(tags.into_iter().map(stringify_tag).collect()),
                _ => None,
            }),
            created_at: row.try_get("created_at").map_err(DomainError::internal)?,
            updated_at: row.try_get("updated_at").map_err(DomainError::internal)?,
            deleted_at: row.try_get("deleted_at").map_err(DomainError::internal)?,
        })
    }
}

// Python definition readers also accept JSON carried inside a string.
fn decode_stored_json(value: Option<Value>) -> Option<Value> {
    match value? {
        Value::String(text) => serde_json::from_str(&text).ok(),
        value => Some(value),
    }
}

fn stringify_tag(value: Value) -> String {
    if let Value::String(text) = value {
        return text;
    }
    let serialized = value.to_string();
    python_json::parse(serialized.as_bytes()).map_or(serialized, |value| pystr::str_of(&value))
}

pub struct CreateDefinition {
    pub project_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub version: String,
    pub definition_json: Value,
    pub canvas_json: Option<Value>,
    pub source: DefinitionSource,
    pub tags: Option<Vec<String>>,
}

#[derive(Default)]
pub struct ListDefinitions<'a> {
    pub project_id: Option<Uuid>,
    pub enabled: Option<bool>,
    pub include_deleted: bool,
    pub tag: Option<&'a str>,
}

pub struct PipelineStore {
    pool: Arc<Pool>,
}

impl PipelineLoader for PipelineStore {
    fn load_pipeline<'a>(
        &'a self,
        name: &'a str,
        project: Uuid,
    ) -> BoxFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            let Some(row) = self
                .get_by_name(name, Some(project), false)
                .await
                .map_err(|error| error.to_string())?
            else {
                return Ok(None);
            };
            let mut definition = row.definition_json;
            let object = definition
                .as_object_mut()
                .ok_or_else(|| "Stored pipeline definition is not an object".to_owned())?;
            object.insert("enabled".to_owned(), Value::Bool(row.enabled));
            Ok(Some(definition))
        })
    }
}

impl PipelineStore {
    pub fn new(pool: Pool) -> Self {
        Self::from_shared_pool(Arc::new(pool))
    }

    /// Use the daemon's existing pool, including its active write fence.
    pub fn from_shared_pool(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    pub async fn create(
        &self,
        mut input: CreateDefinition,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        input.definition_json = parse_definition(input.definition_json.take())?;
        input.canvas_json = parse_canvas(input.canvas_json.take())?;

        self.pool
            .transaction(None, async |txn| insert_definition(txn, input).await)
            .await
            .map_err(|error: WriteError| error.0)
    }

    pub async fn get(
        &self,
        id: Uuid,
        include_deleted: bool,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        let client = self.pool.get().await.map_err(DomainError::internal)?;
        let row = client
            .query_opt(
                "SELECT * FROM pipeline_definitions WHERE id = $1 AND ($2 OR deleted_at IS NULL)",
                &[&id, &include_deleted],
            )
            .await
            .map_err(DomainError::internal)?
            .ok_or_else(|| {
                DomainError::new(
                    DomainErrorClass::Missing,
                    format!("Pipeline definition {id} not found"),
                )
            })?;
        PipelineDefinitionRow::from_row(&row)
    }

    pub async fn get_by_name(
        &self,
        name: &str,
        project_id: Option<Uuid>,
        include_deleted: bool,
    ) -> Result<Option<PipelineDefinitionRow>, DomainError> {
        let client = self.pool.get().await.map_err(DomainError::internal)?;
        let row = client
            .query_opt(
                "SELECT * FROM pipeline_definitions
             WHERE name = $1 AND (project_id = $2 OR project_id IS NULL)
               AND ($3 OR deleted_at IS NULL)
             ORDER BY project_id NULLS LAST LIMIT 1",
                &[&name, &project_id, &include_deleted],
            )
            .await
            .map_err(DomainError::internal)?;
        row.as_ref()
            .map(PipelineDefinitionRow::from_row)
            .transpose()
    }

    pub async fn list(
        &self,
        filters: ListDefinitions<'_>,
    ) -> Result<Vec<PipelineDefinitionRow>, DomainError> {
        self.list_scoped(filters, false).await
    }

    /// Read the enabled catalog visible to a local checkout, or globals outside a project.
    pub async fn list_local_catalog(
        &self,
        project_id: Option<Uuid>,
    ) -> Result<Vec<PipelineDefinitionRow>, DomainError> {
        self.list_scoped(
            ListDefinitions {
                project_id,
                enabled: Some(true),
                ..ListDefinitions::default()
            },
            project_id.is_none(),
        )
        .await
    }

    async fn list_scoped(
        &self,
        filters: ListDefinitions<'_>,
        globals_only: bool,
    ) -> Result<Vec<PipelineDefinitionRow>, DomainError> {
        let tag = filters.tag.map(|tag| json!([tag]));
        let rows = self
            .pool
            .read_snapshot::<_, TransactionError, _>(async |txn| {
                txn.query(
                    "SELECT * FROM pipeline_definitions
             WHERE ($1::uuid IS NULL OR project_id = $1 OR project_id IS NULL)
               AND ($2::boolean IS NULL OR enabled = $2)
               AND ($3 OR deleted_at IS NULL)
               AND ($4::jsonb IS NULL OR tags @> $4)
               AND (NOT $5 OR project_id IS NULL)
             ORDER BY name",
                    &[
                        &filters.project_id,
                        &filters.enabled,
                        &filters.include_deleted,
                        &tag,
                        &globals_only,
                    ],
                )
                .await
            })
            .await
            .map_err(DomainError::internal)?;
        rows.iter().map(PipelineDefinitionRow::from_row).collect()
    }
}

async fn insert_definition(
    txn: &Transaction<'_>,
    mut input: CreateDefinition,
) -> Result<PipelineDefinitionRow, WriteError> {
    let tags = input.tags.map(Value::from);
    let source = input.source.as_str();
    validate_definition_regex(txn, &input.name, &input.definition_json).await?;
    input.definition_json["name"] = Value::String(input.name.clone());
    let row = txn
        .query_opt(
            "INSERT INTO pipeline_definitions
             (id, project_id, name, description, enabled, version, definition_json,
              canvas_json, source, tags)
             VALUES (gen_random_uuid(), $1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (name, project_id) WHERE deleted_at IS NULL DO NOTHING
             RETURNING *",
            &[
                &input.project_id,
                &input.name,
                &input.description,
                &input.enabled,
                &input.version,
                &input.definition_json,
                &input.canvas_json,
                &source,
                &tags,
            ],
        )
        .await?
        .ok_or_else(|| WriteError(live_name_conflict(&input.name, input.project_id)))?;
    let row = PipelineDefinitionRow::from_row(&row).map_err(WriteError)?;
    touch_revision_in_pool(txn, "pipelines").await?;
    Ok(row)
}

fn parse_definition(value: Value) -> Result<Value, DomainError> {
    let definition = parse_input_json(value)?;
    if !definition.is_object() {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "pipeline definition_json must be an object",
        ));
    }
    Ok(definition)
}

fn parse_canvas(value: Option<Value>) -> Result<Option<Value>, DomainError> {
    value
        .filter(|value| !value.is_null())
        .map(parse_input_json)
        .transpose()
}

async fn validate_definition_regex(
    txn: &Transaction<'_>,
    name: &str,
    definition: &Value,
) -> Result<(), WriteError> {
    validate_regex_cap(txn, name, definition, cap_patterns)
        .await
        .map_err(|error| {
            WriteError(match error {
                PublishError::RegexCap(message) => {
                    DomainError::new(DomainErrorClass::Validation, message)
                }
                error => DomainError::internal(error),
            })
        })
}

fn parse_input_json(value: Value) -> Result<Value, DomainError> {
    match value {
        Value::String(text) => serde_json::from_str(&text)
            .map_err(|error| DomainError::new(DomainErrorClass::Validation, error.to_string())),
        value => Ok(value),
    }
}

fn live_name_conflict(name: &str, project: Option<Uuid>) -> DomainError {
    let scope = project.map_or_else(|| "global".into(), |id| format!("project {id}"));
    DomainError::new(
        DomainErrorClass::Conflict,
        format!(
            "Pipeline definition {} already exists in {scope}",
            pystr::repr(name)
        ),
    )
}

struct WriteError(DomainError);

impl From<TransactionError> for WriteError {
    fn from(error: TransactionError) -> Self {
        Self(DomainError::internal(error))
    }
}
