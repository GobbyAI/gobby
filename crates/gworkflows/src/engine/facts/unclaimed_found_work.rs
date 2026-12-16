//! Pending found work from an admitted session's open unclaimed task candidates.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use time::UtcOffset;

use super::FactReads;
use crate::engine::observers::{Read, arm_time};

pub(in crate::engine) static USER_DEFERRAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:do not|don't|dont|must not|without)\s+(?:fix|change|edit|modify|implement)|",
        r"\b(?:only|just)\s+(?:review|assess|audit|diagnose|explain|report|answer)|",
        r"\b(?:review|assessment|audit|diagnosis|report|q&a)\s+(?:only|deliverable)\b|",
        r"\bjust\s+file\b|\bfile\s+(?:it|them|these)\s+for\s+later\b",
    ))
    .expect("valid user-deferral pattern")
});

pub(in crate::engine) async fn unclaimed_found_work(
    reads: &dyn FactReads,
    session_id: &str,
    armed_at: &Value,
    user_prompt: &str,
    deferred: &BTreeSet<String>,
) -> Vec<String> {
    // The time crate admits years outside Python's datetime range.
    let Some(armed_at) = arm_time(armed_at)
        .and_then(|time| time.checked_to_offset(UtcOffset::UTC))
        .filter(|time| (1..=9999).contains(&time.year()))
    else {
        return Vec::new();
    };
    if USER_DEFERRAL.is_match(user_prompt) {
        return Vec::new();
    }
    let Read::Available(rows) = reads
        .unclaimed_found_work_candidates(session_id, armed_at)
        .await
    else {
        return Vec::new();
    };
    rows.into_iter()
        .filter(|row| !excluded_labels(&row.labels))
        .filter_map(|row| row.seq_num.map(|sequence| format!("#{sequence}")))
        .filter(|reference| !deferred.contains(reference))
        .collect()
}

fn excluded_labels(labels: &Value) -> bool {
    let decoded;
    let labels = if let Some(raw) = labels.as_str() {
        decoded = serde_json::from_str::<Value>(raw).ok();
        decoded.as_ref().and_then(Value::as_array)
    } else {
        labels.as_array()
    };
    labels
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|label| {
            matches!(label, "needs-decision" | "needs-planning" | "clean-window")
                || label.starts_with("expansion-run:")
        })
}

#[cfg(test)]
#[path = "unclaimed_found_work_tests.rs"]
mod tests;
