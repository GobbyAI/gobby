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

impl Checkpoint {
    fn same_round(&self, other: &Self) -> bool {
        self.evidence_id == other.evidence_id
            && self.plan_hash == other.plan_hash
            && self.round_number == other.round_number
            && self.session_id == other.session_id
            && self.round_result == other.round_result
    }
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
    checkpoints_in_lines(text, &lines[start..end])
}

fn checkpoints_in_lines(text: &str, lines: &[&str]) -> Result<Vec<Checkpoint>, EvidenceError> {
    let mut lines = lines.iter().copied();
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
pub fn append_round_entry(
    path: &std::path::Path,
    current: &[u8],
    prose: &str,
    fence: &[u8],
) -> Result<Option<Vec<u8>>, EvidenceError> {
    use crate::document::{collect_headings, compute_fence_mask, split_plan_lines};
    use crate::validation::validate_implementation_structure;

    let invalid = |message| EvidenceError::refusal("invalid_round_entry", message);
    let prose = prose.trim();
    if prose.is_empty() {
        return Err(invalid("round entry prose cannot be empty"));
    }
    let fence =
        std::str::from_utf8(fence).map_err(|_| invalid("checkpoint must be valid UTF-8"))?;
    let [checkpoint]: [Checkpoint; 1] = checkpoints_in_lines(fence, &split_plan_lines(fence))?
        .try_into()
        .map_err(|_| {
            invalid("round entry checkpoint must contain exactly one canonical checkpoint")
        })?;
    let mut expected = parse_checkpoints(current)?;
    if let Some(existing) = expected
        .iter()
        .find(|item| item.evidence_id == checkpoint.evidence_id)
    {
        return if existing.same_round(&checkpoint) {
            Ok(None)
        } else {
            Err(EvidenceError::refusal(
                "checkpoint_reconciliation_error",
                "conflicting V1 checkpoint for evidence",
            ))
        };
    }
    expected.push(checkpoint);
    let text = std::str::from_utf8(current).map_err(|_| invalid("plan must be valid UTF-8"))?;
    let lines = split_plan_lines(text);
    if compute_fence_mask(&lines).1.is_some() {
        return Err(EvidenceError::refusal(
            "invalid_plan_fence",
            "plan has an unclosed fence",
        ));
    }
    let headings = collect_headings(&lines);
    let mut matches = headings
        .iter()
        .enumerate()
        .filter(|(_, heading)| heading.section_id == Some("V1"));
    let (index, heading) = matches
        .next()
        .ok_or_else(|| EvidenceError::refusal("missing_plan_section", "plan has no V1 section"))?;
    if matches.next().is_some() {
        return Err(EvidenceError::refusal(
            "duplicate_manifest_key",
            "duplicate manifest key: V1",
        ));
    }
    let offset = |raw: &str| raw.as_ptr().addr() - text.as_ptr().addr();
    let start = offset(heading.raw);
    let end = headings
        .get(index + 1)
        .map_or(text.len(), |heading| offset(heading.raw));
    let section = text[start..end].trim_end();
    let suffix = &text[end..];
    let separator = if suffix.is_empty() { "" } else { "\n" };
    let updated = format!(
        "{}{section}\n\n{prose}\n\n{fence}{separator}{suffix}",
        &text[..start]
    )
    .into_bytes();
    validate_implementation_structure(path, &updated, None)
        .map_err(|_| invalid("plan does not parse after round entry"))?;
    let actual = parse_checkpoints(&updated)?;
    if actual.len() != expected.len()
        || !actual
            .iter()
            .zip(&expected)
            .all(|(left, right)| left.same_round(right))
    {
        return Err(invalid(
            "round entry checkpoint list must equal current checkpoints plus the supplied canonical checkpoint",
        ));
    }
    Ok(Some(updated))
}
