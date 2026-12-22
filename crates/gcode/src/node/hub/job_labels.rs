//! Community label storage and prompt helpers for the hub-side job.

use postgres::GenericClient;
use serde_json::Value;

use crate::communities::{LabelSource, StoredCommunity};

pub(crate) const ATTEMPT_COOLOFF_SECONDS: i32 = 300;

pub(crate) struct LabelUpdate<'a> {
    pub label: &'a str,
    pub source: LabelSource,
    pub confidence: Option<f64>,
    pub model: Option<&'a str>,
    pub labeled_signature: &'a str,
}

pub(crate) struct GeneratedLabel<'a> {
    pub name: &'a str,
    pub rationale: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct OversizeCommunityState;

pub(crate) fn get_unlabeled_communities(
    _conn: &mut impl GenericClient,
    _machine_id: &str,
    _project_id: &str,
    _limit: i64,
    _cooloff_seconds: i32,
) -> anyhow::Result<Vec<StoredCommunity>> {
    Ok(Vec::new())
}

pub(crate) fn update_community_label(
    _conn: &mut impl GenericClient,
    _machine_id: &str,
    _project_id: &str,
    _community_id: i32,
    _member_signature: &str,
    _update: LabelUpdate<'_>,
) -> anyhow::Result<bool> {
    Ok(false)
}

pub(crate) fn mark_community_labels_attempted(
    _conn: &mut impl GenericClient,
    _machine_id: &str,
    _rows: &[(&str, i32, &str)],
) -> anyhow::Result<u64> {
    Ok(0)
}

pub(crate) fn sanitize_community_label(_text: &str, _members: &[String]) -> Option<String> {
    None
}

pub(crate) fn community_state(
    _community: &StoredCommunity,
    _generated: Option<GeneratedLabel<'_>>,
) -> Result<Value, OversizeCommunityState> {
    Ok(Value::Null)
}

pub(crate) fn label_prompt(_community: &StoredCommunity) -> String {
    String::new()
}

#[cfg(test)]
mod serial_db;
#[cfg(test)]
mod tests;
