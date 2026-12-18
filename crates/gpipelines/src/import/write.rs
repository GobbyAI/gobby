use serde_json::Value;
use uuid::Uuid;

use crate::import::{
    ImportFile, ImportIssue, ImportKind, ImportPlan, PipelineImportReport, ScanState,
};
use crate::model;

const PROJECT_IMPORT_TAG: &str = "project-workflow-import";

use super::mutations::{UpdateOrigin, is_bundled};
use super::{
    CreateDefinition, DefinitionPatch, DefinitionSource, DomainError, DomainErrorClass,
    PipelineDefinitionRow, PipelineStore, Transaction, WriteError, insert_definition,
    touch_revision_in_pool,
};

pub(crate) async fn apply(
    store: &PipelineStore,
    plan: &ImportPlan,
) -> Result<PipelineImportReport, DomainError> {
    let mut report = PipelineImportReport {
        issues: plan.issues().to_vec(),
        ..PipelineImportReport::default()
    };
    let mut on_disk = Vec::new();
    for file in plan
        .files()
        .iter()
        .filter(|file| file.kind == ImportKind::Pipeline)
    {
        match upsert(store, plan.project_id(), file).await {
            Ok(()) => {
                report.upserted += 1;
                on_disk.extend(file.names.iter().cloned());
            }
            Err(error) => report.issues.push(ImportIssue {
                path: file.path.clone(),
                message: match error.class() {
                    DomainErrorClass::Validation => "Invalid pipeline definition",
                    DomainErrorClass::Conflict | DomainErrorClass::Forbidden => {
                        "Pipeline definition conflicts with existing ownership"
                    }
                    _ => "Could not write pipeline definition",
                }
                .into(),
            }),
        }
    }
    if let Some(project_id) = plan.project_id()
        && plan.state() == ScanState::Complete
        && report.issues.is_empty()
    {
        report.retired = retire(store, project_id, &on_disk).await?;
    }
    Ok(report)
}

impl PipelineStore {
    pub(crate) fn landed_import_pool(&self) -> &gobby_core::postgres_pool::Pool {
        &self.pool
    }
}

pub(crate) async fn upsert(
    store: &PipelineStore,
    project_id: Option<Uuid>,
    file: &ImportFile,
) -> Result<(), DomainError> {
    let normalized = model::normalize(file.body.clone())?;
    let Some(name) = normalized["name"].as_str() else {
        return Err(model::invalid("Missing pipeline name"));
    };
    let tags = normalized["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if tags.iter().any(|tag| tag == PipelineStore::OWNERSHIP_TAG) {
        return Err(model::invalid("Reserved pipeline tag"));
    }
    let override_bundled = file.body["override"] == true
        || tags
            .iter()
            .any(|tag| matches!(tag.as_str(), "override" | "override:true"));
    let definition = file.body.clone();
    let description = normalized["description"].as_str().map(str::to_owned);
    let enabled = normalized["enabled"] == true;
    let version = normalized["version"].as_str().unwrap_or("1.0").to_owned();
    store
        .pool
        .transaction(None, async |txn| {
            check_name(txn, name, project_id).await?;
            gobby_templates::sync::rules::validate_regex_cap(
                txn,
                name,
                &definition,
                gobby_workflows::condition::regex_specs::cap_patterns,
            )
            .await
            .map_err(|error| match error {
                gobby_templates::sync::rules::PublishError::RegexCap(_) => WriteError(
                    model::invalid("Pipeline definition exceeds the configured regex cap"),
                ),
                other => WriteError(DomainError::internal(other)),
            })?;
            let rows = txn
                .query(
                    "SELECT * FROM pipeline_definitions
             WHERE name = $1 AND (project_id = $2 OR project_id IS NULL)
               AND deleted_at IS NULL
             ORDER BY project_id NULLS FIRST FOR UPDATE",
                    &[&name, &project_id],
                )
                .await?;
            let mut current = None;
            for row in rows {
                let row = PipelineDefinitionRow::from_row(&row).map_err(WriteError)?;
                if row.project_id.is_none() && is_bundled(&row) && !override_bundled {
                    return Err(conflict());
                }
                if row.project_id == project_id {
                    current = Some(row);
                }
            }
            if let Some(row) = current {
                let mut tags = tags;
                if is_bundled(&row) {
                    tags.push(PipelineStore::OWNERSHIP_TAG.to_owned());
                }
                mark_project_import(
                    &mut tags,
                    project_id,
                    row.source == DefinitionSource::Installed,
                );
                let patch = DefinitionPatch {
                    description: Some(description),
                    enabled: Some(enabled),
                    version: Some(version),
                    definition_json: Some(definition),
                    tags: Some(Some(tags)),
                    ..DefinitionPatch::default()
                };
                PipelineStore::update_locked(txn, row, patch, UpdateOrigin::Sync).await?;
            } else {
                let mut tags = tags;
                mark_project_import(&mut tags, project_id, true);
                insert_definition(
                    txn,
                    CreateDefinition {
                        project_id,
                        name: name.to_owned(),
                        description,
                        enabled,
                        version,
                        definition_json: definition,
                        canvas_json: None,
                        source: DefinitionSource::Installed,
                        tags: Some(tags),
                    },
                )
                .await?;
            }
            Ok(())
        })
        .await
        .map_err(|error: WriteError| error.0)
}

/// Python's `_mark_project_import`: a project's installed, unbundled row records that the checkout
/// owns it, after the YAML tags.
fn mark_project_import(tags: &mut Vec<String>, project_id: Option<Uuid>, installed: bool) {
    if project_id.is_some()
        && installed
        && !tags.iter().any(|tag| {
            matches!(
                tag.as_str(),
                PipelineStore::OWNERSHIP_TAG | PROJECT_IMPORT_TAG
            )
        })
    {
        tags.push(PROJECT_IMPORT_TAG.to_owned());
    }
}

async fn check_name(
    txn: &Transaction<'_>,
    name: &str,
    project_id: Option<Uuid>,
) -> Result<(), WriteError> {
    gobby_templates::landed_import::lock_landed_definition_names(txn, [name]).await?;
    let taken: bool = txn
        .query_one(
            "SELECT EXISTS (
             SELECT 1 FROM agent_definitions
             WHERE name = $1 AND (project_id = $2 OR project_id IS NULL) AND deleted_at IS NULL
             UNION ALL
             SELECT 1 FROM rule_definitions
             WHERE name = $1 AND (project_id = $2 OR project_id IS NULL) AND deleted_at IS NULL
             UNION ALL
             SELECT 1 FROM session_variable_defaults
             WHERE name = $1 AND (project_id = $2 OR project_id IS NULL) AND deleted_at IS NULL
         )",
            &[&name, &project_id],
        )
        .await?
        .get(0);
    if taken {
        return Err(conflict());
    }
    Ok(())
}

fn conflict() -> WriteError {
    WriteError(DomainError::new(
        DomainErrorClass::Conflict,
        "Pipeline name conflicts with existing definition ownership",
    ))
}

pub(crate) async fn retire(
    store: &PipelineStore,
    project_id: Uuid,
    on_disk: &[String],
) -> Result<usize, DomainError> {
    store.pool.transaction(None, async |txn| {
        let rows = txn.query(
            "SELECT * FROM pipeline_definitions
             WHERE project_id = $1 AND source = 'installed' AND deleted_at IS NULL
               AND NOT (name = ANY($2))
             ORDER BY id FOR UPDATE",
            &[&project_id, &on_disk],
        ).await?;
        let mut retired = Vec::new();
        for row in rows {
            let row = PipelineDefinitionRow::from_row(&row).map_err(WriteError)?;
            if !is_bundled(&row) {
                retired.push(row.id);
            }
        }
        if !retired.is_empty() {
            txn.execute(
                "UPDATE pipeline_definitions
                 SET deleted_at = statement_timestamp(), updated_at = statement_timestamp()
                 WHERE id = ANY($1) AND project_id = $2 AND source = 'installed' AND deleted_at IS NULL",
                &[&retired, &project_id],
            ).await?;
            touch_revision_in_pool(txn, "pipelines").await?;
        }
        Ok(retired.len())
    }).await.map_err(|error: WriteError| error.0)
}
