//! Managed coverage YAML identity, regeneration, and removal.

use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::guarded_files::{FileError, PlanFolder};
use crate::registry::PlanRecord;

const COVERAGE: &str = "coverage";
const AUDIT: &str = "coverage/.regenerate.log";
const OBLIGATION_FIELDS: &[&str] = &["status", "leaves", "deferral_target", "detail"];

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error(transparent)]
    File(#[from] FileError),
    #[error("{0} is empty after sanitization")]
    EmptyComponent(&'static str),
    #[error("coverage manifest path already belongs to a different identity")]
    ForeignIdentity,
    #[error(
        "coverage manifest identity already exists with plan hash '{existing}'; \
         new hash is '{new}'"
    )]
    HashCollision { existing: String, new: String },
    #[error("the coverage manifest cannot be encoded")]
    Encoding(#[source] serde_yaml::Error),
}

fn path(record: &PlanRecord) -> Result<PathBuf, ManifestError> {
    let project = component(&record.project_id.to_string(), "project_id")?;
    let root = record
        .root_task_ref
        .strip_prefix('#')
        .unwrap_or(&record.root_task_ref);
    let root = component(root, "root_task_ref")?;
    let plan = component(&record.plan_id, "plan_id")?;
    Ok(PathBuf::from(COVERAGE)
        .join(project)
        .join(root)
        .join(format!("{plan}.coverage.yaml")))
}

fn component(input: &str, kind: &'static str) -> Result<String, ManifestError> {
    let clean: String = input
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let clipped = clean.trim_matches(['-', '.', '_']);
    if clipped.is_empty() {
        return Err(ManifestError::EmptyComponent(kind));
    }
    let mut value = if clipped.len() > 64 {
        let hash = hex::encode(Sha256::digest(input.as_bytes()));
        format!("{}-{}", &clipped[..56], &hash[..7])
    } else {
        clipped.to_owned()
    };
    let upper = value.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            upper.strip_prefix(prefix).is_some_and(|number| {
                number.len() == 1 && matches!(number.as_bytes()[0], b'1'..=b'9')
            })
        });
    if reserved {
        value.push('_');
    }
    Ok(value)
}

fn stored_manifest(bytes: Option<&[u8]>) -> Option<Value> {
    bytes.and_then(|bytes| serde_yaml::from_slice(bytes).ok())
}

fn identity_matches(old: &Value, record: &PlanRecord) -> Result<bool, ManifestError> {
    let header = &old["header"];
    let identity = ["project_id", "root_task_ref", "plan_id"]
        .map(|field| header[field].as_str().filter(|field| !field.is_empty()));
    match identity {
        [Some(project), Some(root), Some(plan)]
            if project == record.project_id.to_string()
                && root == record.root_task_ref
                && plan == record.plan_id =>
        {
            Ok(true)
        }
        [Some(_), Some(_), Some(_)] => Err(ManifestError::ForeignIdentity),
        _ => Ok(false),
    }
}

fn preserve_rows(payload: &mut Value, existing: &Value) {
    let expected = &payload["header"]["task_tree_source_hash"];
    if expected.as_str().is_none_or(str::is_empty)
        || expected != &existing["header"]["task_tree_source_hash"]
    {
        return;
    }
    let Some(rows) = payload["rows"].as_array_mut() else {
        return;
    };
    let mut preserved = false;
    let supported = |row: &Value| matches!(row["status"].as_str(), Some("covered" | "deferred"));
    for row in rows {
        if !supported(row) {
            continue;
        }
        let Some(old) = existing["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .find(|old| old["section_id"] == row["section_id"] && old["item_id"] == row["item_id"])
        else {
            continue;
        };
        if supported(old)
            && row["plan_node_hash"]
                .as_str()
                .is_some_and(|hash| !hash.is_empty())
            && old["plan_node_hash"] == row["plan_node_hash"]
        {
            for field in OBLIGATION_FIELDS {
                if let Some(value) = old.get(*field) {
                    row[*field] = value.clone();
                }
            }
            preserved = true;
        }
    }
    if preserved
        && payload["header"]["evidence"]
            .as_array()
            .is_some_and(Vec::is_empty)
        && existing["header"]["evidence"].is_array()
    {
        payload["header"]["evidence"] = existing["header"]["evidence"].clone();
    }
}

/// Publish an evaluated report under the plan guard. Recheck the input plan and any prior
/// manifest immediately before replacing the YAML. Only `regenerate` replaces a manifest of
/// another plan hash or without a readable identity, and carries stable rows over.
pub fn publish_coverage(
    folder: &PlanFolder,
    plan: &Path,
    plan_bytes: &[u8],
    record: &PlanRecord,
    payload: Value,
    regenerate: bool,
) -> Result<PathBuf, ManifestError> {
    publish_coverage_from_checkout(
        folder,
        &PlanFolder::stored_path(plan),
        plan_bytes,
        record,
        payload,
        regenerate,
    )
}

/// Publish a managed manifest for a checkout-relative source.
pub fn publish_coverage_from_checkout(
    folder: &PlanFolder,
    plan: &Path,
    plan_bytes: &[u8],
    record: &PlanRecord,
    mut payload: Value,
    regenerate: bool,
) -> Result<PathBuf, ManifestError> {
    let new_hash = record.plan_hash.as_deref().unwrap_or_default();
    if !identity_matches(&payload, record)? || payload["header"]["plan_hash"] != new_hash {
        return Err(ManifestError::ForeignIdentity);
    }
    let target = path(record)?;
    folder.refuse_case_aliases(&target)?;
    let previous = folder.optional(&target)?;
    let existing = stored_manifest(previous.as_deref());
    let audit = match existing.as_ref() {
        Some(old) if identity_matches(old, record)? => {
            let old_hash = old["header"]["plan_hash"].as_str().unwrap_or_default();
            if regenerate {
                preserve_rows(&mut payload, old);
            } else if old_hash != new_hash {
                return Err(ManifestError::HashCollision {
                    existing: old_hash.to_owned(),
                    new: new_hash.to_owned(),
                });
            }
            (old_hash != new_hash).then_some(old_hash)
        }
        _ if previous.is_some() && !regenerate => return Err(ManifestError::ForeignIdentity),
        _ => previous.as_ref().map(|_| "invalid-manifest"),
    };
    let rendered = serde_yaml::to_string(&payload).map_err(ManifestError::Encoding)?;
    if let Some(previous_hash) = audit {
        let path = Path::new(AUDIT);
        let before = folder.optional(path)?;
        let mut log = before.clone().unwrap_or_default();
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let line = format!(
            "{timestamp} {} {} {} {} -> {}\n",
            record.project_id,
            record.root_task_ref.escape_default(),
            record.plan_id.escape_default(),
            previous_hash.escape_default(),
            record
                .plan_hash
                .as_deref()
                .unwrap_or_default()
                .escape_default()
        );
        log.extend(line.as_bytes());
        folder.publish_coverage(path, before.as_deref(), &log, plan, plan_bytes)?;
    }
    folder.publish_coverage(
        &target,
        previous.as_deref(),
        rendered.as_bytes(),
        plan,
        plan_bytes,
    )?;
    Ok(folder.absolute(&target))
}

/// Remove the managed artifact if it still belongs to this plan.
pub fn remove_coverage(folder: &PlanFolder, record: &PlanRecord) -> Result<(), ManifestError> {
    let target = path(record)?;
    let Some(content) = folder.optional(&target)? else {
        return Ok(());
    };
    if let Some(old) = stored_manifest(Some(&content)) {
        identity_matches(&old, record)?;
    }
    folder.remove_coverage(&target, &content)?;
    Ok(())
}
