use gobby_core::json::{Json, RAW_CANONICAL, dumps};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

use super::{EvidenceError, store::ReviewEvidence, verify_reviewed};
use crate::document::{collect_headings, split_plan_lines};

const FENCE: &str = "```json plan-review-round";

#[derive(Debug, Deserialize)]
pub struct Checkpoint {
    pub evidence_id: Uuid,
    pub plan_hash: String,
    pub round_number: i32,
    pub session_id: Uuid,
    pub round_result: Value,
    #[serde(skip)]
    offset: usize,
}

/// Read the canonical V1 checkpoint envelopes, leaving older round results opaque.
pub fn parse_checkpoints(bytes: &[u8]) -> Result<Vec<Checkpoint>, EvidenceError> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid_checkpoint())?;
    let lines = split_plan_lines(text);
    let headings = collect_headings(&lines);
    let Some(position) = headings
        .iter()
        .position(|heading| heading.section_id == Some("V1"))
    else {
        return Ok(Vec::new());
    };
    let start = headings[position].line_index + 1;
    let end = headings
        .get(position + 1)
        .map_or(lines.len(), |heading| heading.line_index);
    let mut lines = lines[start..end].iter().copied();
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    while let Some(line) = lines.next() {
        if line.trim() != FENCE {
            continue;
        }
        let mut checkpoint: Checkpoint = lines
            .next()
            .and_then(|line| serde_json::from_str(line).ok())
            .ok_or_else(invalid_checkpoint)?;
        if lines.next().map(str::trim) != Some("```")
            || checkpoint.round_number <= 0
            || checkpoint.plan_hash.is_empty()
            || !checkpoint.round_result.is_object()
            || !seen.insert(checkpoint.evidence_id)
        {
            return Err(invalid_checkpoint());
        }
        checkpoint.offset = line.as_ptr().addr() - text.as_ptr().addr();
        result.push(checkpoint);
    }
    Ok(result)
}

/// Render a previously validated round result in the canonical V1 checkpoint shape.
pub fn render_checkpoint(
    record: &ReviewEvidence,
    result: &Value,
) -> Result<Vec<u8>, EvidenceError> {
    let session = record.session_id.ok_or_else(|| {
        EvidenceError::refusal(
            "not_interactive_evidence",
            "V1 checkpoints require interactive evidence",
        )
    })?;
    let payload = json!({
        "evidence_id": record.id.to_string(),
        "plan_hash": record.plan_hash,
        "round_number": record.round_number,
        "session_id": session.to_string(),
        "round_result": result,
    });
    let body = dumps(&Json::from(&payload), RAW_CANONICAL).map_err(|_| {
        EvidenceError::refusal("invalid_round_result", "round result is not canonical JSON")
    })?;
    Ok(format!("{FENCE}\n{body}\n```\n").into_bytes())
}

/// Require a canonical checkpoint and unchanged review-owned sections.
pub fn verify_checkpoint(
    record: &ReviewEvidence,
    result: &Value,
    current: &[u8],
) -> Result<(), EvidenceError> {
    verify_reviewed(&record.sections, current)?;
    let expected = render_checkpoint(record, result)?;
    if !parse_checkpoints(current)?.into_iter().any(|checkpoint| {
        checkpoint.evidence_id == record.id && current[checkpoint.offset..].starts_with(&expected)
    }) {
        return Err(EvidenceError::refusal(
            "missing_v1_checkpoint",
            "interactive finalization requires the durable V1 checkpoint",
        ));
    }
    Ok(())
}

fn invalid_checkpoint() -> EvidenceError {
    EvidenceError::refusal(
        "checkpoint_reconciliation_error",
        "review checkpoint is malformed or conflicts with the recorded round",
    )
}
