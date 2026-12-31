//! Rule registry publication and delivery disposition migration.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use gobby_assets::{AssetTree, BUNDLED};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use serde_json::{Map, Value};

use crate::rule_digest::{compute_definition_hash, resolve_sync_placeholders};
use crate::rule_normalization::{
    normalize_rule_yaml_entry, prepare_rule_definition_for_persist, strings, truthy,
};
use crate::yaml;

use super::BUNDLED_TAG;
use super::revisions::pool_database_error;
use super::rule_store::{self, Publication, RegexExtractor};
use super::rule_sweep;
use super::store_handle::StoreHandle;

pub use super::revisions::touch_revision_in_pool;
pub use super::rule_store::{
    PreparedRule, PublishError, RuleWrite, collect_regex_fields, validate_regex_cap,
    validate_regex_cap_in_pool,
};

const RULES_ROOT: &str = "workflows/rules";

/// One successfully enumerated file, with a path relative to its rule root.
pub struct RuleFile<'a> {
    pub relative_path: &'a Path,
    pub text: &'a str,
    pub project_id: Option<&'a str>,
}

/// Rules from a single source tag. Only an authoritative scan may retire rows.
pub struct RuleScan<'a> {
    pub files: &'a [RuleFile<'a>],
    pub tag: &'a str,
    pub project_id: Option<&'a str>,
    pub authoritative: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RuleSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub disposition_updated: usize,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DispositionReport {
    pub updated: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// Publish rules from the one embedded asset tree.
pub async fn sync_embedded_rules(pool: &Pool) -> RuleSyncReport {
    sync_embedded_rules_with_extractor(pool, |_| Vec::new()).await
}

/// [`sync_embedded_rules`] with the caller's regex extractor.
pub async fn sync_embedded_rules_with_extractor(
    pool: &Pool,
    extract: RegexExtractor,
) -> RuleSyncReport {
    let mut report = RuleSyncReport::default();
    let files = embedded_rule_files(&mut report);
    sync_scan(pool, embedded_scan(&files), report, extract).await
}

/// Publishes the embedded rules through `store` and leaves the disposition migration to the
/// caller, because it runs on a connection of its own.
pub(super) async fn sync_embedded_rules_in(
    store: StoreHandle<'_, '_>,
    extract: RegexExtractor,
) -> RuleSyncReport {
    let mut report = RuleSyncReport::default();
    let files = embedded_rule_files(&mut report);
    sync_rules(store, embedded_scan(&files), report, extract).await
}

fn embedded_scan<'a>(files: &'a [RuleFile<'a>]) -> RuleScan<'a> {
    RuleScan {
        files,
        tag: BUNDLED_TAG,
        project_id: None,
        authoritative: true,
    }
}

fn embedded_rule_files(report: &mut RuleSyncReport) -> Vec<RuleFile<'static>> {
    let mut files = Vec::new();
    for (relative_path, bytes) in bundled_rule_files(BUNDLED.under(RULES_ROOT)) {
        match std::str::from_utf8(bytes) {
            Ok(text) => files.push(RuleFile {
                relative_path,
                text,
                project_id: None,
            }),
            Err(error) => report.errors.push(format!(
                "Failed to read rule file '{RULES_ROOT}/{}': {error}",
                relative_path.display()
            )),
        }
    }
    files
}

/// Publish an enumerated set and merge the disposition sweep into its report.
pub async fn sync_bundled_rules(pool: &Pool, scan: RuleScan<'_>) -> RuleSyncReport {
    sync_bundled_rules_with_extractor(pool, scan, |_| Vec::new()).await
}

/// Publish a rule scan with the caller's pattern extractor.
pub async fn sync_bundled_rules_with_extractor(
    pool: &Pool,
    scan: RuleScan<'_>,
    extract: RegexExtractor,
) -> RuleSyncReport {
    sync_scan(pool, scan, RuleSyncReport::default(), extract).await
}

async fn sync_scan(
    pool: &Pool,
    scan: RuleScan<'_>,
    report: RuleSyncReport,
    extract: RegexExtractor,
) -> RuleSyncReport {
    FenceCapture::current()
        .unwrap_or_else(|| pool.capture_fence())
        .scope(async {
            let mut report = sync_rules(StoreHandle::Pool(pool), scan, report, extract).await;
            let disposition = migrate_rule_delivery_dispositions(pool).await;
            report.disposition_updated = disposition.updated;
            report.errors.extend(disposition.errors);
            report
        })
        .await
}

async fn sync_rules(
    store: StoreHandle<'_, '_>,
    scan: RuleScan<'_>,
    mut report: RuleSyncReport,
    extract: RegexExtractor,
) -> RuleSyncReport {
    let mut on_disk = HashSet::new();
    for file in scan.files {
        sync_file(store, file, scan.tag, &mut report, &mut on_disk, extract).await;
    }
    if scan.authoritative
        && !scan.files.is_empty()
        && report.errors.is_empty()
        && let Err(error) = rule_store::retire_missing(
            store,
            &on_disk,
            scan.tag,
            scan.project_id,
            &mut report.orphaned,
        )
        .await
    {
        report.errors.push(format!(
            "Failed to retire rules: {}",
            pool_database_error(error)
        ));
    }
    report
}

fn active_rule_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "yaml")
        && !path
            .components()
            .any(|component| component.as_os_str() == "deprecated")
}

fn bundled_rule_files<'a>(
    files: impl Iterator<Item = (&'a str, &'a [u8])>,
) -> Vec<(&'a Path, &'a [u8])> {
    let mut files: Vec<_> = files
        .filter_map(|(path, bytes)| {
            let relative = Path::new(path).strip_prefix(RULES_ROOT).ok()?;
            active_rule_file(relative).then_some((relative, bytes))
        })
        .collect();
    files.sort_by_key(|(path, _)| *path);
    files
}

/// Hash of the matching immutable bundled rule document, if one exists.
pub fn bundled_rule_template_hash(name: &str) -> Option<&'static str> {
    static HASHES: OnceLock<HashMap<String, String>> = OnceLock::new();
    HASHES
        .get_or_init(|| rule_template_hashes(&BUNDLED))
        .get(name)
        .map(String::as_str)
}

fn rule_template_hashes(assets: &AssetTree) -> HashMap<String, String> {
    let mut hashes = HashMap::new();
    for (path, bytes) in bundled_rule_files(assets.under(RULES_ROOT)) {
        let Ok(text) = std::str::from_utf8(bytes) else {
            continue;
        };
        let Ok(Value::Object(file)) = yaml::decode(text) else {
            continue;
        };
        let Some(Value::Object(rules)) = file.get("rules") else {
            continue;
        };
        let dir_group = path
            .parent()
            .and_then(|parent| parent.components().next())
            .map(|component| Value::String(component.as_os_str().to_string_lossy().into_owned()));
        let file_group = file
            .get("group")
            .filter(|value| truthy(Some(value)))
            .or(dir_group.as_ref());
        for (name, data) in rules {
            let Some(data) = data.as_object() else {
                continue;
            };
            let body = template_body(data, file_group, file.get("audience"));
            match resolve_sync_placeholders(&Value::Object(body).to_string())
                .and_then(|json| compute_definition_hash(&json))
            {
                Ok(hash) => {
                    hashes.insert(name.clone(), hash);
                }
                Err(_) => break,
            }
        }
    }
    hashes
}

fn template_body(
    data: &Map<String, Value>,
    group: Option<&Value>,
    audience: Option<&Value>,
) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert(
        "event".into(),
        data.get("event").cloned().unwrap_or(Value::Null),
    );
    if let Some(effects) = data.get("effects") {
        body.insert("effects".into(), effects.clone());
    } else if let Some(effect) = data.get("effect") {
        body.insert("effects".into(), Value::Array(vec![effect.clone()]));
    }
    for (key, fallback) in [
        ("when", None),
        ("match", None),
        ("group", group),
        ("agent_scope", None),
        ("audience", audience),
        ("tools", None),
    ] {
        if let Some(value) = data
            .get(key)
            .or(fallback)
            .filter(|value| truthy(Some(value)))
        {
            body.insert(key.into(), value.clone());
        }
    }
    body
}

async fn sync_file(
    store: StoreHandle<'_, '_>,
    file: &RuleFile<'_>,
    tag: &str,
    report: &mut RuleSyncReport,
    on_disk: &mut HashSet<(String, Option<String>)>,
    extract: RegexExtractor,
) {
    let data = match yaml::decode(file.text) {
        Ok(data) => data,
        Err(error) => {
            report.errors.push(format!(
                "Failed to parse rule file '{}': {error}",
                file.relative_path.display()
            ));
            return;
        }
    };
    if !data.is_object() {
        return;
    }
    let Some(entries) = data.get("rules").and_then(Value::as_object) else {
        report.skipped += 1;
        return;
    };
    let filename = file
        .relative_path
        .file_name()
        .unwrap_or(file.relative_path.as_os_str());
    let filename = filename.to_string_lossy();
    let mut defaults = Map::new();
    let mut components = file.relative_path.components();
    let first = components.next();
    let directory = first
        .filter(|_| components.next().is_some())
        .map(|component| Value::from(component.as_os_str().to_string_lossy().as_ref()));
    let group = data
        .get("group")
        .filter(|value| truthy(Some(value)))
        .cloned()
        .or(directory);
    defaults.extend(group.map(|group| ("group".to_owned(), group)));
    if let Some(audience) = data.get("audience").filter(|audience| !audience.is_null()) {
        defaults.insert("audience".to_owned(), audience.clone());
    }
    for (name, entry) in entries {
        let Some(entry) = entry.as_object() else {
            report
                .errors
                .push(format!("Rule '{name}' in {filename} is not a dict"));
            continue;
        };
        on_disk.insert((name.clone(), file.project_id.map(str::to_owned)));
        let empty = Value::Array(Vec::new());
        let tags = entry
            .get("tags")
            .or_else(|| data.get("tags"))
            .unwrap_or(&empty);
        if !strings(tags) {
            report
                .errors
                .push(format!("Rule '{name}' tags must be a list of strings"));
            continue;
        }
        let sources = entry
            .get("sources")
            .or_else(|| data.get("sources"))
            .filter(|sources| !sources.is_null());
        if sources.is_some_and(|sources| !strings(sources)) {
            report
                .errors
                .push(format!("Rule '{name}' sources must be a list of strings"));
            continue;
        }
        let mut tags = tags.as_array().cloned().unwrap_or_default();
        if !tags.iter().any(|value| value.as_str() == Some(tag)) {
            tags.push(Value::from(tag));
        }
        let requested_override = entry
            .get("override")
            .or_else(|| data.get("override"))
            .and_then(Value::as_bool)
            == Some(true);
        let published = async {
            let collision = rule_store::bundled_collision(store, name, tag)
                .await
                .map_err(pool_database_error)?;
            if collision && !requested_override {
                return Ok(Publication::Skipped);
            }
            let rule = RuleWrite {
                name,
                definition: prepare_for_sync(name, entry, &defaults, tags)?,
                project_id: file.project_id,
                sources,
                sync_tag: tag,
                override_bundled: collision && requested_override,
            };
            rule_store::publish(store, rule, extract)
                .await
                .map_err(PublishError::message)
        }
        .await;
        match published {
            Ok(Publication::Created) => report.synced += 1,
            Ok(Publication::Updated) => report.updated += 1,
            Ok(Publication::Skipped) => report.skipped += 1,
            Err(error) => report.errors.push(format!(
                "Failed to sync rule '{name}' from {filename}: {error}"
            )),
        }
    }
}

pub(crate) fn prepare_for_sync(
    name: &str,
    entry: &Map<String, Value>,
    defaults: &Map<String, Value>,
    tags: Vec<Value>,
) -> Result<PreparedRule, String> {
    let mut entry = entry.clone();
    entry.insert("tags".to_owned(), Value::Array(tags));
    let mut normalized = normalize_rule_yaml_entry(&entry, defaults)?;
    let unresolved = Value::Object(normalized.body).to_string();
    let resolved = resolve_sync_placeholders(&unresolved).map_err(|error| error.to_string())?;
    let resolved = serde_json::from_str(&resolved).map_err(|error| error.to_string())?;
    let body = Value::Object(prepare_rule_definition_for_persist(name, resolved)?);
    let description = normalized
        .metadata
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let tags = match normalized.metadata.shift_remove("tags") {
        Some(Value::Array(tags)) => tags,
        _ => return Err("Invalid rule definition: invalid tags".to_owned()),
    };
    Ok(PreparedRule {
        body,
        description,
        enabled: normalized
            .metadata
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        priority: normalized
            .metadata
            .get("priority")
            .map_or_else(|| "100".to_owned(), Value::to_string),
        tags,
    })
}

/// Apply the registry-wide legacy disposition migration on its own.
pub async fn migrate_rule_delivery_dispositions(pool: &Pool) -> DispositionReport {
    match pool.get().await {
        Ok(mut client) => rule_sweep::run(&mut client).await,
        Err(error) => DispositionReport {
            errors: vec![format!("delivery disposition: partial failure: {error}")],
            ..DispositionReport::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_rule_files_follow_python_path_component_order() {
        let entries = [
            ("workflows/rules/a-b.yaml", b"first".as_slice()),
            ("workflows/rules/a/x.yaml", b"second".as_slice()),
            ("workflows/rules/deprecated/y.yaml", b"excluded".as_slice()),
        ];
        let ordered = bundled_rule_files(entries.into_iter());
        assert_eq!(
            ordered,
            [
                (Path::new("a/x.yaml"), b"second".as_slice()),
                (Path::new("a-b.yaml"), b"first".as_slice()),
            ]
        );
    }
}

#[cfg(test)]
mod template_hash_tests {
    use super::*;

    #[test]
    fn bundled_rule_template_hashes_match_python_projection_and_file_order() {
        let assets = AssetTree::new(&[
            ("workflows/rules/omega/last.yaml", b"rules:\n  synthetic-hash-duplicate:\n    event: later\n    effects: []\n    effect: {label: unused}\n"),
            ("workflows/rules/alpha/first.yaml", b"group: file-group\naudience: synthetic-audience\nrules:\n  synthetic-hash-one:\n    event: synthetic-event\n    effect: {label: example}\n    when: ordinary text\n    match: {}\n    description: ignored\n    group: null\n    tools: [sample]\n  synthetic-hash-duplicate: {event: earlier}\n"),
            ("workflows/rules/root.yaml", b"audience: file-audience\nrules:\n  synthetic-hash-root:\n    description: only metadata\n    agent_scope: []\n    audience: null\n"),
            ("workflows/rules/deprecated/archived.yaml", b"rules: {synthetic-hash-deprecated: {event: archived}}\n"),
        ]);
        let hashes = rule_template_hashes(&assets);
        assert_eq!(hashes.len(), 3);
        assert_eq!(
            hashes.get("synthetic-hash-one").map(String::as_str),
            Some("9d3bffadd88eedf99a2dece3e60980007aac23f9d1ae23fc1248f3ffef284888")
        );
        assert_eq!(
            hashes.get("synthetic-hash-duplicate").map(String::as_str),
            Some("204da30ab631bac3ebb85dd9449877fddb95d43b75b83769e789a2d42f6a8c45")
        );
        assert_eq!(
            hashes.get("synthetic-hash-root").map(String::as_str),
            Some("a095f8e74799e63e6ae04eccd3049cda97911c4321ddff5c60da0d1278f96e84")
        );
        assert!(!hashes.contains_key("synthetic-hash-deprecated"));
        assert!(!hashes.contains_key("synthetic-hash-missing"));
    }
}
