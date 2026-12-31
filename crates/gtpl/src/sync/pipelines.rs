//! Bundled pipeline publication.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use gobby_assets::BUNDLED;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use serde_json::{Map, Value};

use crate::agent_model::python::{lax_bool, strip};
use crate::yaml;

use super::BUNDLED_TAG;
use super::pipeline_store::{self, Publication};
use super::python_value::value_repr;
use super::revisions::pool_database_error;
use super::store_handle::StoreHandle;

const WORKFLOWS_ROOT: &str = "workflows";
const PIPELINES_ROOT: &str = "workflows/pipelines";

/// One enumerated pipeline candidate, including any asset read failure.
pub struct PipelineFile<'a> {
    pub relative_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Publication counts and errors for a single scan.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PipelineSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub errors: Vec<String>,
}

/// Pipeline body and row metadata prepared from a bundled definition.
pub struct PipelineTemplate {
    pub name: String,
    pub body: Value,
    pub description: Option<String>,
    pub enabled: bool,
    pub version: String,
    pub tags: Vec<String>,
}

/// Select the top-level workflow YAML and direct members of the pipelines directory.
pub fn is_bundled_pipeline_path(path: &Path) -> bool {
    path.parent().is_some_and(|parent| {
        parent == Path::new(WORKFLOWS_ROOT) || parent == Path::new(PIPELINES_ROOT)
    }) && path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".yaml"))
}

/// Publish pipelines from the embedded workflow tree.
pub async fn sync_embedded_pipelines(pool: &Pool) -> PipelineSyncReport {
    let files: Vec<_> = embedded_pipeline_files().collect();
    sync_bundled_pipelines(pool, &files).await
}

/// Bundled pipeline bodies used to detect drift and restore a definition.
pub fn embedded_pipeline_templates() -> impl Iterator<Item = (String, Value)> {
    embedded_pipeline_files()
        .filter_map(|file| prepare_bundled_pipeline(file.contents.ok()?).ok().flatten())
        .map(|template| (template.name, template.body))
}

pub(super) fn embedded_pipeline_files() -> impl Iterator<Item = PipelineFile<'static>> {
    BUNDLED.under(WORKFLOWS_ROOT).filter_map(|(key, bytes)| {
        let relative_path = Path::new(key);
        is_bundled_pipeline_path(relative_path).then(|| PipelineFile {
            relative_path,
            contents: std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8"),
        })
    })
}

/// Reconcile installed pipeline rows from an enumerated bundle. Callers must
/// only supply bundled assets, which pass the generic engine validation gate.
pub async fn sync_bundled_pipelines(pool: &Pool, files: &[PipelineFile<'_>]) -> PipelineSyncReport {
    FenceCapture::current()
        .unwrap_or_else(|| pool.capture_fence())
        .scope(sync_pipelines(StoreHandle::Pool(pool), files))
        .await
}

pub(super) async fn sync_pipelines(
    store: StoreHandle<'_, '_>,
    files: &[PipelineFile<'_>],
) -> PipelineSyncReport {
    let mut report = PipelineSyncReport::default();
    let mut candidates: Vec<_> = files
        .iter()
        .filter(|file| is_bundled_pipeline_path(file.relative_path))
        .collect();
    // Python enumerates root candidates first, then the pipelines directory.
    candidates.sort_by_key(|file| {
        (
            file.relative_path.parent() == Some(Path::new(PIPELINES_ROOT)),
            file.relative_path,
        )
    });
    let mut complete = !candidates.is_empty();
    if !complete {
        return report;
    }
    let mut on_disk = HashSet::new();
    for file in candidates {
        match file
            .contents
            .map_err(str::to_owned)
            .and_then(prepare_bundled_pipeline)
        {
            Ok(Some(pipeline)) => {
                match pipeline_store::publish(store, &pipeline).await {
                    Ok(Publication::Created) => report.synced += 1,
                    Ok(Publication::Updated) => report.updated += 1,
                    Ok(Publication::Skipped) => report.skipped += 1,
                    Err(error) => {
                        complete = false;
                        report
                            .errors
                            .push(file_error(file.relative_path, &pool_database_error(error)));
                    }
                }
                on_disk.insert(pipeline.name);
            }
            Ok(None) => complete = false,
            Err(error) => {
                complete = false;
                report.errors.push(file_error(file.relative_path, &error));
            }
        }
    }
    if complete
        && let Err(error) =
            pipeline_store::retire_missing(store, &on_disk, &mut report.orphaned).await
    {
        report.errors.push(format!(
            "Failed to retire pipelines: {}",
            pool_database_error(error)
        ));
    }
    report
}

fn file_error(path: &Path, detail: &str) -> String {
    format!(
        "Failed to sync workflow definition '{}': {detail}",
        path.display()
    )
}

/// Decode the bundle shape and separate stored JSON from row metadata.
/// Pipeline engine validation and operator-file import belong to PIPE-1.
pub fn prepare_bundled_pipeline(contents: &str) -> Result<Option<PipelineTemplate>, String> {
    Ok(prepare_body(yaml::decode(contents)?))
}

fn prepare_body(body: Value) -> Option<PipelineTemplate> {
    let fields = body.as_object()?;
    if fields.get("type").and_then(Value::as_str) != Some("pipeline") || !valid_steps(fields) {
        return None;
    }
    let name = fields.get("name")?.as_str()?.to_owned();
    let description = match fields.get("description") {
        Some(Value::Null) => None,
        Some(value) => Some(value.as_str()?.to_owned()),
        None => Some(String::new()),
    };
    let enabled = fields
        .get("enabled")
        .map_or(Some(true), |value| lax_bool(value).ok())?;
    let version = match fields.get("version") {
        None => "1.0".to_owned(),
        Some(Value::String(value)) => value.clone(),
        Some(value) => value_repr(value),
    };
    let mut tags = BTreeSet::from([BUNDLED_TAG.to_owned()]);
    if let Some(value) = fields.get("tags") {
        for tag in value.as_array()? {
            let tag = tag.as_str()?;
            if strip(tag).is_empty() {
                return None;
            }
            tags.insert(tag.to_owned());
        }
    }
    Some(PipelineTemplate {
        name,
        body,
        description,
        enabled,
        version,
        tags: tags.into_iter().collect(),
    })
}

fn valid_steps(fields: &Map<String, Value>) -> bool {
    let deprecated = match fields.get("deprecated").map(lax_bool).transpose() {
        Ok(value) => value.unwrap_or(false),
        Err(_) => return false,
    };
    let steps = match fields.get("steps") {
        Some(Value::Array(steps)) if !steps.is_empty() => steps,
        Some(Value::Array(_)) | None => return deprecated,
        _ => return false,
    };
    let mut ids = HashSet::new();
    steps.iter().all(|step| {
        let Some(id) = step.get("id").and_then(Value::as_str) else {
            return false;
        };
        ids.insert(id)
            && step.get("activate_workflow").is_none()
            && ["exec", "prompt", "invoke_pipeline", "mcp", "wait"]
                .iter()
                .filter(|key| step.get(**key).is_some_and(|value| !value.is_null()))
                .count()
                == 1
    })
}
