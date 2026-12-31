//! Bundled variable lookup and publication.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gobby_assets::{AssetTree, BUNDLED};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use serde_json::{Map, Value, json};
use tokio_postgres::error::SqlState;

use crate::agent_model::python::repr;
use crate::rule_digest::compute_definition_hash;
use crate::rule_normalization::truthy;
use crate::yaml;

use super::BUNDLED_TAG;
use super::revisions::pool_database_error;
use super::store_handle::StoreHandle;
use super::variable_store::{self, Publication};

const VARIABLES_ROOT: &str = "workflows/variables";
const USER_TAG: &str = "user";

/// The fields used to restore a bundled variable and detect template drift.
#[derive(Debug, PartialEq, Eq)]
pub struct EmbeddedVariableTemplate {
    pub default_value: Value,
    pub description: Option<String>,
    pub definition_hash: String,
}

/// Looks up an exact variable name in the embedded bundle for restore or drift checks.
///
/// The last valid entry in sorted YAML path order wins.
pub fn embedded_variable_template(name: &str) -> Option<EmbeddedVariableTemplate> {
    variable_template_from(&BUNDLED, name)
}

fn variable_template_from(assets: &AssetTree, name: &str) -> Option<EmbeddedVariableTemplate> {
    let mut files: Vec<_> = assets
        .under(VARIABLES_ROOT)
        .filter(|(path, _)| path.ends_with(".yaml"))
        .collect();
    // Python sorts Path objects by components, so a directory can sort before a sibling file.
    files.sort_unstable_by(|(left, _), (right, _)| left.split('/').cmp(right.split('/')));
    files.into_iter().rev().find_map(|(_, bytes)| {
        let body = yaml::decode(std::str::from_utf8(bytes).ok()?).ok()?;
        let entry = body.get("variables")?.get(name)?.as_object()?;
        let description = variable_description(entry)
            .ok()?
            .filter(|description| !description.is_empty());
        let default_value = entry.get("value").unwrap_or(&Value::Null);
        let mut projection = json!({"variable": name, "value": default_value});
        if let Some(description) = description {
            projection["description"] = json!(description);
        }
        let definition_hash = compute_definition_hash(&projection.to_string()).ok()?;
        Some(EmbeddedVariableTemplate {
            default_value: default_value.clone(),
            description: description.map(str::to_owned),
            definition_hash,
        })
    })
}

#[cfg(test)]
#[path = "variables/tests.rs"]
mod tests;

/// One enumerated variable candidate, including any asset read failure.
pub struct VariableFile<'a> {
    pub relative_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Publication counts and errors for a single scan.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct VariableSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub errors: Vec<String>,
}

pub(super) struct VariableTemplate<'a> {
    pub(super) name: &'a str,
    pub(super) default_value: &'a Value,
    pub(super) description: Option<&'a str>,
    pub(super) enabled: bool,
    pub(super) tags: &'a Value,
    pub(super) sync_tag: &'a str,
}

/// Publish the variable defaults in the embedded bundle.
pub async fn sync_embedded_variables(pool: &Pool) -> VariableSyncReport {
    sync_bundled_variables(pool, &embedded_variable_files()).await
}

pub(super) fn embedded_variable_files() -> Vec<VariableFile<'static>> {
    BUNDLED
        .under(VARIABLES_ROOT)
        .map(|(key, bytes)| VariableFile {
            relative_path: Path::new(key),
            contents: std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8"),
        })
        .collect()
}

/// Publish a complete bundled scan, retiring missing defaults only after a clean scan.
pub async fn sync_bundled_variables(pool: &Pool, files: &[VariableFile<'_>]) -> VariableSyncReport {
    FenceCapture::current()
        .unwrap_or_else(|| pool.capture_fence())
        .scope(sync_bundled_in(StoreHandle::Pool(pool), files))
        .await
}

pub(super) async fn sync_bundled_in(
    store: StoreHandle<'_, '_>,
    files: &[VariableFile<'_>],
) -> VariableSyncReport {
    let candidates = files
        .iter()
        .filter(|file| {
            file.relative_path.parent() == Some(Path::new(VARIABLES_ROOT))
                && file
                    .relative_path
                    .extension()
                    .is_some_and(|ext| ext == "yaml")
        })
        .collect();
    sync_variables(store, candidates, BUNDLED_TAG).await
}

/// Publish the user's own variable files from all of their roots together. A default that no
/// root names any more is retired, only after a scan without errors.
pub async fn sync_user_variables(pool: &Pool, roots: &[PathBuf]) -> VariableSyncReport {
    let mut paths = Vec::new();
    for root in roots {
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return unreadable_root(root, &error),
        };
        for entry in entries {
            match entry {
                Ok(entry) => paths.push(entry.path()),
                Err(error) => return unreadable_root(root, &error),
            }
        }
    }
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "yaml"));
    let contents: Vec<_> = paths
        .iter()
        .map(|path| std::fs::read_to_string(path).map_err(|error| error.to_string()))
        .collect();
    let files: Vec<_> = paths
        .iter()
        .zip(&contents)
        .map(|(path, contents)| VariableFile {
            relative_path: path,
            contents: contents.as_deref().map_err(String::as_str),
        })
        .collect();
    FenceCapture::current()
        .unwrap_or_else(|| pool.capture_fence())
        .scope(sync_variables(
            StoreHandle::Pool(pool),
            files.iter().collect(),
            USER_TAG,
        ))
        .await
}

/// An incomplete listing must not retire the defaults of the files it missed.
fn unreadable_root(root: &Path, error: &std::io::Error) -> VariableSyncReport {
    VariableSyncReport {
        errors: vec![format!(
            "Failed to read variable directory '{}': {error}",
            root.display()
        )],
        ..VariableSyncReport::default()
    }
}

async fn sync_variables(
    store: StoreHandle<'_, '_>,
    mut candidates: Vec<&VariableFile<'_>>,
    sync_tag: &str,
) -> VariableSyncReport {
    let mut report = VariableSyncReport::default();
    if candidates.is_empty() {
        return report;
    }
    candidates.sort_by_key(|file| file.relative_path);
    let mut on_disk = HashSet::new();
    for file in candidates {
        let body = match file
            .contents
            .map_err(str::to_owned)
            .and_then(|contents| yaml::decode(contents).map_err(|error| error.to_string()))
        {
            Ok(body) => body,
            Err(error) => {
                report.errors.push(file_error(file.relative_path, &error));
                continue;
            }
        };
        let Some(body) = body.as_object() else {
            continue;
        };
        let Some(variables) = body.get("variables").and_then(Value::as_object) else {
            report.skipped += 1;
            continue;
        };
        let tags = match file_tags(body.get("tags"), sync_tag) {
            Ok(tags) => tags,
            Err(error) => {
                report.errors.push(file_error(file.relative_path, error));
                continue;
            }
        };
        let filename = file
            .relative_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        for (name, entry) in variables {
            let Some(entry) = entry.as_object() else {
                report
                    .errors
                    .push(format!("Variable '{name}' in {filename} is not a dict"));
                continue;
            };
            on_disk.insert(name.clone());
            let result = match prepare(name, entry, &tags, sync_tag) {
                Ok(template) => variable_store::publish(store, &template)
                    .await
                    .map_err(|error| publication_error(name, error)),
                Err(error) => Err(error.to_owned()),
            };
            match result {
                Ok(Publication::Created) => report.synced += 1,
                Ok(Publication::Updated) => report.updated += 1,
                Ok(Publication::Skipped) => report.skipped += 1,
                Err(error) => report.errors.push(format!(
                    "Failed to sync variable '{name}' from {filename}: {error}"
                )),
            }
        }
    }
    if report.errors.is_empty()
        && let Err(error) =
            variable_store::retire_missing(store, &on_disk, sync_tag, &mut report.orphaned).await
    {
        report.errors.push(format!(
            "Failed to retire variables: {}",
            pool_database_error(error)
        ));
    }
    report
}

fn prepare<'a>(
    name: &'a str,
    entry: &'a Map<String, Value>,
    tags: &'a Value,
    sync_tag: &'a str,
) -> Result<VariableTemplate<'a>, &'static str> {
    Ok(VariableTemplate {
        name,
        default_value: entry.get("value").unwrap_or(&Value::Null),
        description: variable_description(entry)?,
        enabled: entry.get("enabled").is_none_or(|value| truthy(Some(value))),
        tags,
        sync_tag,
    })
}

pub(crate) fn variable_description(
    entry: &Map<String, Value>,
) -> Result<Option<&str>, &'static str> {
    match entry.get("description") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(description)) => Ok(Some(description)),
        _ => Err("Invalid variable definition: description: Input should be a valid string"),
    }
}

fn file_tags(tags: Option<&Value>, sync_tag: &str) -> Result<Value, &'static str> {
    let mut tags = match tags.filter(|value| truthy(Some(value))) {
        None => Vec::new(),
        Some(Value::Array(tags)) => {
            if tags.iter().any(|tag| tag == sync_tag) {
                return Ok(Value::Array(tags.clone()));
            }
            tags.clone()
        }
        Some(tag @ Value::String(text)) if text.contains(sync_tag) => return Ok(tag.clone()),
        Some(Value::String(text)) => text
            .chars()
            .map(|ch| Value::String(ch.to_string()))
            .collect(),
        Some(tag @ Value::Object(map)) if map.contains_key(sync_tag) => return Ok(tag.clone()),
        Some(Value::Object(map)) => map.keys().cloned().map(Value::String).collect(),
        Some(Value::Bool(_)) => return Err("argument of type 'bool' is not iterable"),
        Some(Value::Number(number)) if number.is_f64() => {
            return Err("argument of type 'float' is not iterable");
        }
        Some(Value::Number(_)) => return Err("argument of type 'int' is not iterable"),
        Some(Value::Null) => unreachable!("falsey tags are filtered out"),
    };
    tags.push(Value::String(sync_tag.to_owned()));
    Ok(Value::Array(tags))
}

fn file_error(path: &Path, error: &str) -> String {
    format!(
        "Failed to parse variable file '{}': {error}",
        path.display()
    )
}

fn publication_error(name: &str, error: TransactionError) -> String {
    if let TransactionError::Server(server) = &error
        && server.as_db_error().is_some_and(|error| {
            error.code() == &SqlState::UNIQUE_VIOLATION
                && error.constraint() == Some("uq_session_var_defs_live_name")
        })
    {
        return format!(
            "Session variable default {} already exists in global",
            repr(name)
        );
    }
    pool_database_error(error)
}
