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
    let existing_hash = header["plan_hash"]
        .as_str()
        .ok_or(MatrixError::MissingHash)?;
    if existing_hash != plan_hash {
        return Err(MatrixError::StaleHash {
            existing: existing_hash.to_owned(),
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
        .map(|(key, hash)| (*key, hash.as_str()))
        .collect();
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    for row in input["rows"].as_array().into_iter().flatten() {
        let section = field(row, "section_id");
        let item = field(row, "item_id");
        let node = field(row, "plan_node_hash");
        let key = (section, item);
        let status = match hashes.get(&key) {
            Some(expected) => {
                seen.insert(key);
                match field(row, "status") {
                    status @ ("covered" | "deferred" | "missing" | "invalid")
                        if node == *expected =>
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
            "status": status, "leaves": leaves, "deferral_target": row["deferral_target"].as_str(),
            "detail": field(row, "detail"),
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
            "root_task_ref": header["root_task_ref"].as_str(), "project_id": header["project_id"].as_str(),
            "generated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            "task_tree_source": "matrix-file", "task_tree_source_hash": hex::encode(Sha256::digest(matrix)),
            "evidence_summary": [], "evidence": [],
        },
        "rows": rows,
    }))
}

fn field<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}
