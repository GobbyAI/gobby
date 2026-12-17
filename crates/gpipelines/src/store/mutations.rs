//! Changes to existing pipeline definitions.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_templates::sync::rules::touch_revision_in_pool;
use serde_json::Value;
use tokio_postgres::{Row, error::SqlState};
use uuid::Uuid;

use super::{
    CreateDefinition, DefinitionSource, PipelineDefinitionRow, PipelineStore, WriteError,
    live_name_conflict, parse_canvas, parse_definition, validate_definition_regex,
};

/// Omit a field to keep its value. For nullable fields, `Some(None)` clears the value.
#[derive(Default)]
pub struct DefinitionPatch {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub version: Option<String>,
    pub definition_json: Option<Value>,
    pub canvas_json: Option<Option<Value>>,
    pub tags: Option<Option<Vec<String>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateOrigin {
    Store,
    Sync,
    Http,
    Mcp,
}

impl PipelineStore {
    pub(crate) const OWNERSHIP_TAG: &str = "gobby";

    pub async fn update(
        &self,
        id: Uuid,
        patch: DefinitionPatch,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        self.write_update(id, patch, UpdateOrigin::Store).await
    }

    pub async fn update_from_sync(
        &self,
        id: Uuid,
        patch: DefinitionPatch,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        self.write_update(id, patch, UpdateOrigin::Sync).await
    }

    pub(crate) async fn update_from_http(
        &self,
        id: Uuid,
        patch: DefinitionPatch,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        self.write_update(id, patch, UpdateOrigin::Http).await
    }

    pub(crate) async fn update_from_mcp(
        &self,
        id: Uuid,
        patch: DefinitionPatch,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        self.write_update(id, patch, UpdateOrigin::Mcp).await
    }

    async fn write_update(
        &self,
        id: Uuid,
        mut patch: DefinitionPatch,
        origin: UpdateOrigin,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        self.pool
            .transaction(None, async |txn| {
                let mut current = lock_definition(txn, id, false).await?;
                if origin == UpdateOrigin::Sync && current.enabled_pinned {
                    patch.enabled = None;
                }
                if origin == UpdateOrigin::Http
                    && let Some(tags) = &mut patch.tags
                {
                    if let Some(tags) = tags {
                        tags.retain(|tag| tag != Self::OWNERSHIP_TAG);
                    }
                    if is_bundled(&current) {
                        tags.get_or_insert_with(Vec::new)
                            .insert(0, Self::OWNERSHIP_TAG.into());
                    }
                }
                if origin == UpdateOrigin::Mcp
                    && let Some(tags) = &mut patch.tags
                    && is_bundled(&current)
                {
                    let tags = tags.get_or_insert_with(Vec::new);
                    if !tags.iter().any(|tag| tag == Self::OWNERSHIP_TAG) {
                        tags.push(Self::OWNERSHIP_TAG.into());
                    }
                }
                let name = patch.name.as_deref().unwrap_or(&current.name);
                let mut definition = patch
                    .definition_json
                    .map(parse_definition)
                    .transpose()
                    .map_err(WriteError)?;
                if let Some(value) = &definition {
                    validate_definition_regex(txn, name, value).await?;
                } else if patch.name.is_some() {
                    definition = Some(std::mem::take(&mut current.definition_json));
                }
                if let Some(value) = &mut definition {
                    value["name"] = Value::String(name.to_owned());
                }
                if definition.is_none()
                    && patch.description.is_none()
                    && patch.enabled.is_none()
                    && patch.version.is_none()
                    && patch.canvas_json.is_none()
                    && patch.tags.is_none()
                {
                    return Ok(current);
                }

                let set_canvas = patch.canvas_json.is_some();
                let canvas = parse_canvas(patch.canvas_json.flatten()).map_err(WriteError)?;
                let set_tags = patch.tags.is_some();
                let tags = patch.tags.flatten().map(Value::from);
                let pin_enabled = origin != UpdateOrigin::Sync && patch.enabled.is_some();
                let row = txn
                    .query_one(
                        "UPDATE pipeline_definitions SET
                            name = COALESCE($2, name),
                            description = CASE WHEN $3 THEN $4 ELSE description END,
                            enabled = COALESCE($5, enabled),
                            version = COALESCE($6, version),
                            definition_json = COALESCE($7, definition_json),
                            canvas_json = CASE WHEN $8 THEN $9 ELSE canvas_json END,
                            tags = CASE WHEN $10 THEN $11 ELSE tags END,
                            enabled_pinned = enabled_pinned OR $12,
                            updated_at = statement_timestamp()
                         WHERE id = $1 RETURNING *",
                        &[
                            &id,
                            &patch.name,
                            &patch.description.is_some(),
                            &patch.description.flatten(),
                            &patch.enabled,
                            &patch.version,
                            &definition,
                            &set_canvas,
                            &canvas,
                            &set_tags,
                            &tags,
                            &pin_enabled,
                        ],
                    )
                    .await
                    .map_err(|error| map_name_conflict(error, name, current.project_id))?;
                finish_update(txn, &row).await
            })
            .await
            .map_err(|error: WriteError| error.0)
    }

    pub async fn toggle_enabled(&self, id: Uuid) -> Result<PipelineDefinitionRow, DomainError> {
        self.pool
            .transaction(None, async |txn| {
                let row = txn
                    .query_opt(
                        "UPDATE pipeline_definitions
                         SET enabled = NOT enabled, enabled_pinned = TRUE,
                             updated_at = statement_timestamp()
                         WHERE id = $1 AND deleted_at IS NULL RETURNING *",
                        &[&id],
                    )
                    .await?
                    .ok_or_else(|| missing(id, false))?;
                finish_update(txn, &row).await
            })
            .await
            .map_err(|error: WriteError| error.0)
    }

    pub async fn delete(&self, id: Uuid) -> Result<bool, DomainError> {
        self.write_delete(id, false).await
    }

    pub(crate) async fn delete_from_mcp(&self, id: Uuid, force: bool) -> Result<bool, DomainError> {
        self.write_delete(id, !force).await
    }

    async fn write_delete(&self, id: Uuid, protect_bundled: bool) -> Result<bool, DomainError> {
        self.pool
            .transaction(None, async |txn| {
                if protect_bundled {
                    let current = match lock_definition(txn, id, false).await {
                        Ok(row) => row,
                        Err(error) if error.0.class() == DomainErrorClass::Missing => return Ok(false),
                        Err(error) => return Err(error),
                    };
                    if is_bundled(&current) {
                        return Err(WriteError(DomainError::new(
                            DomainErrorClass::Forbidden,
                            format!(
                                "Definition '{}' is bundled and will be re-created on restart. Use force=True to delete anyway.",
                                current.name
                            ),
                        )));
                    }
                }
                let count = txn
                    .execute(
                        "UPDATE pipeline_definitions
                         SET deleted_at = statement_timestamp(), updated_at = statement_timestamp()
                         WHERE id = $1 AND deleted_at IS NULL",
                        &[&id],
                    )
                    .await?;
                let deleted = count != 0;
                if deleted {
                    touch_revision_in_pool(txn, "pipelines").await?;
                }
                Ok(deleted)
            })
            .await
            .map_err(|error: WriteError| error.0)
    }

    pub async fn restore(&self, id: Uuid) -> Result<PipelineDefinitionRow, DomainError> {
        self.pool
            .transaction(None, async |txn| {
                let current = lock_definition(txn, id, true).await?;
                let row = txn
                    .query_one(
                        "UPDATE pipeline_definitions
                         SET deleted_at = NULL, updated_at = statement_timestamp()
                         WHERE id = $1 RETURNING *",
                        &[&id],
                    )
                    .await
                    .map_err(|error| map_name_conflict(error, &current.name, current.project_id))?;
                finish_update(txn, &row).await
            })
            .await
            .map_err(|error: WriteError| error.0)
    }

    pub async fn move_to_project(
        &self,
        id: Uuid,
        project: Uuid,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        self.move_scope(id, DefinitionSource::Project, Some(project))
            .await
    }

    pub async fn move_to_global(&self, id: Uuid) -> Result<PipelineDefinitionRow, DomainError> {
        self.move_scope(id, DefinitionSource::Installed, None).await
    }

    async fn move_scope(
        &self,
        id: Uuid,
        source: DefinitionSource,
        project: Option<Uuid>,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        self.pool
            .transaction(None, async |txn| {
                let current = lock_definition(txn, id, false).await?;
                let row = txn
                    .query_one(
                        "UPDATE pipeline_definitions SET
                            source = $2, project_id = $3, updated_at = statement_timestamp()
                         WHERE id = $1 RETURNING *",
                        &[&id, &source.as_str(), &project],
                    )
                    .await
                    .map_err(|error| map_name_conflict(error, &current.name, project))?;
                finish_update(txn, &row).await
            })
            .await
            .map_err(|error: WriteError| error.0)
    }

    pub async fn duplicate(
        &self,
        id: Uuid,
        name: String,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        let original = self.get(id, false).await?;
        self.create(CreateDefinition {
            project_id: original.project_id,
            name,
            description: original.description,
            enabled: original.enabled,
            version: original.version,
            definition_json: original.definition_json,
            canvas_json: original.canvas_json,
            source: DefinitionSource::Custom,
            tags: original.tags,
        })
        .await
    }
}

fn is_bundled(row: &PipelineDefinitionRow) -> bool {
    row.tags
        .as_ref()
        .is_some_and(|tags| tags.iter().any(|tag| tag == PipelineStore::OWNERSHIP_TAG))
}

async fn lock_definition(
    txn: &Transaction<'_>,
    id: Uuid,
    deleted: bool,
) -> Result<PipelineDefinitionRow, WriteError> {
    let row = txn
        .query_opt(
            "SELECT * FROM pipeline_definitions
             WHERE id = $1 AND (deleted_at IS NOT NULL) = $2 FOR UPDATE",
            &[&id, &deleted],
        )
        .await?
        .ok_or_else(|| missing(id, deleted))?;
    PipelineDefinitionRow::from_row(&row).map_err(WriteError)
}

async fn finish_update(
    txn: &Transaction<'_>,
    row: &Row,
) -> Result<PipelineDefinitionRow, WriteError> {
    let result = PipelineDefinitionRow::from_row(row).map_err(WriteError)?;
    touch_revision_in_pool(txn, "pipelines").await?;
    Ok(result)
}

fn missing(id: Uuid, deleted: bool) -> WriteError {
    let detail = if deleted { " or not deleted" } else { "" };
    WriteError(DomainError::new(
        DomainErrorClass::Missing,
        format!("Pipeline definition {id} not found{detail}"),
    ))
}

fn map_name_conflict(error: TransactionError, name: &str, project: Option<Uuid>) -> WriteError {
    if let TransactionError::Server(error) = &error
        && let Some(detail) = error.as_db_error()
        && detail.code() == &SqlState::UNIQUE_VIOLATION
        && detail.constraint() == Some("uq_pipeline_defs_live_name")
    {
        return WriteError(live_name_conflict(name, project));
    }
    error.into()
}
