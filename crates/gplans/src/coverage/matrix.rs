use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{CoveragePlan, acceptance, plan_node_hash};

#[derive(Debug, thiserror::Error)]
pub enum MatrixError {
    #[error(transparent)]
    Decode(#[from] serde_yaml::Error),
    #[error("coverage matrix requires header.plan_hash")]
    MissingHash,
    #[error("coverage matrix hash '{existing}' does not match plan hash '{expected}'")]
    StaleHash { existing: String, expected: String },
}

/// Reconcile a checked-in matrix with the draft plan using the same acceptance
/// item and node hash used by database-backed coverage.
pub fn evaluate_coverage_matrix(
    plan: &CoveragePlan<'_>,
    plan_id: &str,
    plan_hash: &str,
    matrix: &[u8],
) -> Result<Value, MatrixError> {
    let input: Value = serde_yaml::from_slice(matrix)?;
    let header = &input["header"];
    let existing_hash = optional_text(&header["plan_hash"]).ok_or(MatrixError::MissingHash)?;
    if existing_hash != plan_hash {
        return Err(MatrixError::StaleHash {
            existing: existing_hash.into_owned(),
            expected: plan_hash.to_owned(),
        });
    }

    let items: Vec<_> = plan
        .details
        .sections
        .iter()
        .flat_map(|section| {
            acceptance(section).into_iter().map(move |item| {
                (
                    (section.section_id, item.item_id),
                    plan_node_hash(section, &item),
                )
            })
        })
        .collect();
    let hashes: BTreeMap<_, _> = items
        .iter()
        .map(|(plan_key, hash)| (*plan_key, (*plan_key, hash.as_str())))
        .collect();
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    for row in input["rows"].as_array().into_iter().flatten() {
        let section = field(row, "section_id");
        let item = field(row, "item_id");
        let node = field(row, "plan_node_hash");
        let status = match hashes.get(&(section.as_ref(), item.as_ref())) {
            Some(&(plan_key, expected)) => {
                seen.insert(plan_key);
                match row["status"].as_str().unwrap_or_default() {
                    status @ ("covered" | "deferred" | "missing" | "invalid")
                        if node == expected =>
                    {
                        status
                    }
                    _ => "invalid",
                }
            }
            None => "invalid",
        };
        let leaves: Vec<_> = row["leaves"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|leaf| {
                json!({
                    "leaf_task_ref": field(leaf, "leaf_task_ref"),
                    "validation_criteria_snippet": field(leaf, "validation_criteria_snippet"),
                    "matched_artifact_ref": field(leaf, "matched_artifact_ref"),
                })
            })
            .collect();
        rows.push(json!({
            "section_id": section, "item_id": item, "plan_node_hash": node,
            "status": status, "leaves": leaves, "deferral_target": optional_text(&row["deferral_target"]),
            "detail": optional_text(&row["detail"]).unwrap_or_default(),
        }));
    }
    for ((section, item), node) in &items {
        if !seen.contains(&(*section, *item)) {
            rows.push(json!({
                "section_id": section, "item_id": item, "plan_node_hash": node,
                "status": "missing", "leaves": [], "deferral_target": null, "detail": "",
            }));
        }
    }
    Ok(json!({
        "header": {
            "plan_id": plan_id, "plan_hash": plan_hash,
            "root_task_ref": optional_text(&header["root_task_ref"]), "project_id": optional_text(&header["project_id"]),
            "generated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            "task_tree_source": "matrix-file", "task_tree_source_hash": hex::encode(Sha256::digest(matrix)),
            "evidence_summary": [], "evidence": [],
        },
        "rows": rows,
    }))
}

fn field<'a>(row: &'a Value, key: &str) -> Cow<'a, str> {
    row.get(key).map(coverage_scalar_text).unwrap_or_default()
}

fn optional_text(value: &Value) -> Option<Cow<'_, str>> {
    (!value.is_null())
        .then(|| coverage_scalar_text(value))
        .filter(|value| !value.is_empty())
}

/// Use the plain text spelling of a YAML scalar in coverage identities and evidence.
pub fn coverage_scalar_text(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => Cow::Borrowed(text),
        Value::Null => Cow::Borrowed("None"),
        Value::Bool(true) => Cow::Borrowed("True"),
        Value::Bool(false) => Cow::Borrowed("False"),
        other => Cow::Owned(other.to_string()),
    }
}
