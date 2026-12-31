//! Managed coverage YAML identity, regeneration, and removal.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use gobby_core::casefold::casefold;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[cfg(unix)]
use crate::{
    guarded_files::{FileError, PlanFolder},
    registry::PlanRecord,
};

const COVERAGE: &str = "coverage";
const AUDIT: &str = "coverage/.regenerate.log";
const OBLIGATION_FIELDS: &[&str] = &["status", "leaves", "deferral_target", "detail"];

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error(transparent)]
    #[cfg(unix)]
    File(#[from] FileError),
    #[error(transparent)]
    Io(#[from] io::Error),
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

#[cfg(unix)]
fn path(record: &PlanRecord) -> Result<PathBuf, ManifestError> {
    manifest_path(
        &record.project_id.to_string(),
        &record.root_task_ref,
        &record.plan_id,
    )
}

fn manifest_path(project: &str, root: &str, plan: &str) -> Result<PathBuf, ManifestError> {
    let project = component(project, "project_id")?;
    let root = component(root.strip_prefix('#').unwrap_or(root), "root_task_ref")?;
    let plan = component(plan, "plan_id")?;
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

#[cfg(unix)]
fn identity_matches(old: &Value, record: &PlanRecord) -> Result<bool, ManifestError> {
    matches_identity(
        old,
        [
            &record.project_id.to_string(),
            &record.root_task_ref,
            &record.plan_id,
        ],
    )
}

fn identity(payload: &Value) -> Option<[&str; 3]> {
    let header = &payload["header"];
    let [project, root, plan] = ["project_id", "root_task_ref", "plan_id"]
        .map(|field| header[field].as_str().filter(|field| !field.is_empty()));
    Some([project?, root?, plan?])
}

fn matches_identity(value: &Value, expected: [&str; 3]) -> Result<bool, ManifestError> {
    match identity(value) {
        Some(actual) if actual == expected => Ok(true),
        Some(_) => Err(ManifestError::ForeignIdentity),
        None => Ok(false),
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
#[cfg(unix)]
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
#[cfg(unix)]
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
    let (rendered, audit) = render_manifest(&mut payload, previous.as_deref(), regenerate)?;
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

fn render_manifest(
    payload: &mut Value,
    previous: Option<&[u8]>,
    regenerate: bool,
) -> Result<(String, Option<String>), ManifestError> {
    let expected = identity(payload).ok_or(ManifestError::ForeignIdentity)?;
    let new_hash = payload["header"]["plan_hash"].as_str().unwrap_or_default();
    let existing = stored_manifest(previous);
    let audit = match existing.as_ref() {
        Some(old) if matches_identity(old, expected)? => {
            let old_hash = old["header"]["plan_hash"].as_str().unwrap_or_default();
            if !regenerate && old_hash != new_hash {
                return Err(ManifestError::HashCollision {
                    existing: old_hash.to_owned(),
                    new: new_hash.to_owned(),
                });
            }
            let audit = (old_hash != new_hash).then(|| old_hash.to_owned());
            if regenerate {
                preserve_rows(payload, old);
            }
            audit
        }
        _ if previous.is_some() && !regenerate => return Err(ManifestError::ForeignIdentity),
        _ => previous.map(|_| "invalid-manifest".to_owned()),
    };
    let rendered = serde_yaml::to_string(payload).map_err(ManifestError::Encoding)?;
    Ok((rendered, audit))
}

/// Publish a standalone coverage report from the operator's checkout.
pub fn write_coverage_manifest(
    cwd: &Path,
    requested: Option<&Path>,
    mut payload: Value,
    regenerate: bool,
) -> Result<PathBuf, ManifestError> {
    let [project, root, plan] = ["project_id", "root_task_ref", "plan_id"].map(|field| {
        payload["header"][field]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or(ManifestError::EmptyComponent(field))
    });
    let (project, root, plan) = (project?, root?, plan?);
    let plans = cwd.join(".gobby").join("plans");
    let output = match requested {
        Some(path) => path.to_path_buf(),
        None => plans.join(manifest_path(&project, &root, &plan)?),
    };
    let target = cwd.join(&output);
    refuse_case_aliases(&target, &plans.join(COVERAGE), [&project, &root, &plan])?;
    let previous = match fs::read(&target) {
        Ok(previous) => Some(previous),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let (rendered, audit) = render_manifest(&mut payload, previous.as_deref(), regenerate)?;
    if let Some(previous_hash) = audit {
        let audit_path = plans.join(AUDIT);
        if let Some(parent) = audit_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(audit_path)?;
        writeln!(
            log,
            "{} {} {} {} {} -> {}",
            Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            project.escape_default(),
            root.escape_default(),
            plan.escape_default(),
            previous_hash.escape_default(),
            payload["header"]["plan_hash"]
                .as_str()
                .unwrap_or_default()
                .escape_default()
        )?;
    }
    let parent = target.parent().unwrap_or(cwd);
    fs::create_dir_all(parent)?;
    let mut output_file = tempfile::NamedTempFile::new_in(parent)?;
    output_file.write_all(rendered.as_bytes())?;
    output_file.as_file().sync_all()?;
    output_file.persist(&target).map_err(|error| error.error)?;
    Ok(output)
}

fn refuse_case_aliases(
    target: &Path,
    coverage_root: &Path,
    expected: [&str; 3],
) -> Result<(), ManifestError> {
    let mut folders = vec![(coverage_root.to_owned(), true)];
    if let Some(parent) = target.parent() {
        if !parent.starts_with(coverage_root) {
            folders.push((parent.to_owned(), false));
        }
    }
    while let Some((folder, recursive)) = folders.pop() {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let candidate = entry.path();
            if entry.file_type()?.is_dir() {
                if recursive {
                    folders.push((candidate, true));
                }
                continue;
            }
            if candidate == target
                || !entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".coverage.yaml")
            {
                continue;
            }
            if !same_folded_path(&candidate, target)
                && !namespace_alias(&candidate, target, coverage_root)
            {
                continue;
            }
            let existing = stored_manifest(Some(&fs::read(candidate)?));
            if existing.as_ref().and_then(identity) != Some(expected) {
                return Err(ManifestError::ForeignIdentity);
            }
        }
    }
    Ok(())
}

fn same_folded_path(left: &Path, right: &Path) -> bool {
    left.iter()
        .map(|part| casefold(&part.to_string_lossy()))
        .eq(right.iter().map(|part| casefold(&part.to_string_lossy())))
}

fn namespace_alias(existing: &Path, target: &Path, coverage_root: &Path) -> bool {
    let (Ok(existing), Ok(target)) = (
        existing.strip_prefix(coverage_root),
        target.strip_prefix(coverage_root),
    ) else {
        return false;
    };
    existing
        .iter()
        .zip(target.iter())
        .take(2)
        .any(|(left, right)| {
            left != right && casefold(&left.to_string_lossy()) == casefold(&right.to_string_lossy())
        })
}

/// Remove the managed artifact if it still belongs to this plan.
#[cfg(unix)]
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
