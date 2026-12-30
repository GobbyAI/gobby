//! Bundled agent definition publication.

use std::collections::HashSet;
use std::path::Path;

use gobby_core::postgres_pool::{FenceCapture, Pool};
use serde_json::Value;

use crate::agent_model::python::strip;
use crate::agent_model::{AgentDefinitionBody, InputMode, ValidationIssue};
use crate::agent_store::{self, Publication, Template};
use crate::yaml;

use super::rule_store::RegexExtractor;
use super::store_handle::StoreHandle;

const AGENTS_ROOT: &str = "workflows/agents";

/// One enumerated agent candidate, including any asset read failure.
pub struct AgentFile<'a> {
    pub relative_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Publication counts and errors for one scan.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AgentSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub shadowed: usize,
    pub orphaned: usize,
    pub errors: Vec<String>,
}

/// Publish a complete scan of the existing bundled agent directory.
///
/// Startup must leave this publisher dormant until the registry's configured
/// regex validation covers both parent and child writes.
pub async fn sync_bundled_agents(pool: &Pool, files: &[AgentFile<'_>]) -> AgentSyncReport {
    sync_bundled_agents_with_extractor(pool, files, |_| Vec::new()).await
}

/// Publish bundled agents with the caller's pattern extractor.
pub async fn sync_bundled_agents_with_extractor(
    pool: &Pool,
    files: &[AgentFile<'_>],
    extract: RegexExtractor,
) -> AgentSyncReport {
    FenceCapture::current()
        .unwrap_or_else(|| pool.capture_fence())
        .scope(sync_agents(StoreHandle::Pool(pool), files, extract))
        .await
}

pub(super) async fn sync_agents(
    store: StoreHandle<'_, '_>,
    files: &[AgentFile<'_>],
    extract: RegexExtractor,
) -> AgentSyncReport {
    let mut report = AgentSyncReport::default();
    let mut candidates: Vec<_> = files
        .iter()
        .filter(|file| {
            file.relative_path.parent() == Some(Path::new(AGENTS_ROOT))
                && file
                    .relative_path
                    .file_name()
                    .is_some_and(|name| name.as_encoded_bytes().ends_with(b".yaml"))
        })
        .collect();
    candidates.sort_by_key(|file| file.relative_path);
    let mut on_disk = HashSet::new();
    for file in candidates {
        match sync_file(store, file, &mut on_disk, extract).await {
            Ok(Some(Publication::Created)) => report.synced += 1,
            Ok(Some(Publication::Updated)) => report.updated += 1,
            Ok(Some(Publication::Skipped)) => report.skipped += 1,
            Ok(Some(Publication::Shadowed(error))) => {
                report.errors.push(error);
                report.shadowed += 1;
                report.skipped += 1;
            }
            Ok(None) => {}
            Err(error) => report.errors.push(format!(
                "Failed to sync agent definition '{}': {error}",
                file.relative_path.display()
            )),
        }
    }
    if report.errors.is_empty() {
        match agent_store::retire_missing(store, &on_disk).await {
            Ok(orphaned) => report.orphaned = orphaned,
            Err(error) => report
                .errors
                .push(format!("Failed to retire agents: {error}")),
        }
    }
    report
}

async fn sync_file(
    store: StoreHandle<'_, '_>,
    file: &AgentFile<'_>,
    on_disk: &mut HashSet<String>,
    extract: RegexExtractor,
) -> Result<Option<Publication>, String> {
    let contents = file.contents.map_err(str::to_owned)?;
    let mut raw = yaml::decode(contents).map_err(|error| error.to_string())?;
    let Some(fields) = raw.as_object_mut() else {
        return Ok(None);
    };
    let fallback = file
        .relative_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let name = fields
        .get("name")
        .and_then(Value::as_str)
        .map(strip)
        .filter(|name| !name.is_empty())
        .unwrap_or(&fallback)
        .to_owned();
    on_disk.insert(name.clone());
    fields.insert("name".to_owned(), Value::String(name.clone()));
    let body = AgentDefinitionBody::validate(raw, InputMode::IgnoreExtras)
        .map_err(|issues| model_error(&issues))?;
    let normalized = body.normalized();
    let mut parent = normalized
        .as_object()
        .expect("validated agent object")
        .clone();
    let step_workflow = parent
        .shift_remove("step_workflow")
        .filter(Value::is_object);
    let template = Template {
        name: &name,
        description: normalized["description"].as_str(),
        enabled: normalized["enabled"]
            .as_bool()
            .expect("validated enabled flag"),
        parent,
        step_workflow,
    };
    agent_store::publish(store, template, normalized, extract)
        .await
        .map(Some)
        .map_err(|error| error.to_string())
}

fn model_error(issues: &[ValidationIssue]) -> String {
    let details: Vec<_> = issues
        .iter()
        .map(|issue| {
            if issue.location.is_empty() {
                issue.message.clone()
            } else {
                format!("{}: {}", issue.location.join("."), issue.message)
            }
        })
        .collect();
    format!("Invalid agent definition: {}", details.join("; "))
}
