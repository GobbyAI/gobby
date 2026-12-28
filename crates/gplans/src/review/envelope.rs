use serde_json::Value;
use uuid::Uuid;

use super::{EvidenceError, canonical_digest};

pub const LANES: [(&str, &str); 3] = [
    ("requirements_traceability", "completed"),
    ("repository_blast_radius", "delegated-verified"),
    ("runtime_invariants", "completed"),
];

fn keys(value: &Value, expected: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == expected.len() && expected.iter().all(|key| object.contains_key(*key))
    })
}

pub(super) fn is_digest(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.len() == 64
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Verify the canonical attestation and bind it to the evidence row being finalized.
pub fn validate_round_result(id: Uuid, result: &Value) -> Result<(), EvidenceError> {
    let invalid_result = |message| EvidenceError::refusal("invalid_round_result", message);
    let verdict = result["verdict"].as_str();
    if !matches!(verdict, Some("approved" | "needs_review")) {
        return Err(invalid_result(
            "round_result.verdict must be 'approved' or 'needs_review'",
        ));
    }
    if !result["findings"]
        .as_array()
        .is_some_and(|findings| findings.iter().all(Value::is_object))
    {
        return Err(invalid_result(
            "round_result.findings must be an array of objects",
        ));
    }
    if verdict == Some("approved") {
        if !result["manifest_entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty() && entries.iter().all(Value::is_object))
        {
            return Err(invalid_result(
                "approved round_result requires non-empty manifest_entries",
            ));
        }
        if !result["routing_decisions"].is_object() {
            return Err(invalid_result(
                "approved round_result requires routing_decisions",
            ));
        }
    }
    let attestation = &result["coverage_attestation"];
    validate_attestation(attestation, verdict == Some("approved"))?;
    if verdict == Some("approved") {
        let entries = &result["manifest_entries"];
        let shadow = &attestation["shadow_manifest_status"];
        if shadow["manifest_digest"] != canonical_digest(entries)?
            || shadow["entry_count"].as_u64()
                != entries
                    .as_array()
                    .and_then(|items| u64::try_from(items.len()).ok())
        {
            return Err(invalid_result(
                "approved manifest differs from the coverage attestation",
            ));
        }
    }
    if attestation["evidence_id"]
        .as_str()
        .and_then(|text| Uuid::parse_str(text).ok())
        != Some(id)
    {
        return Err(EvidenceError::refusal(
            "coverage_evidence_mismatch",
            "round result belongs to a different review evidence snapshot",
        ));
    }
    Ok(())
}

fn validate_attestation(attestation: &Value, approval: bool) -> Result<(), EvidenceError> {
    let invalid = |message| EvidenceError::refusal("invalid_coverage_attestation", message);
    if !keys(
        attestation,
        &[
            "version",
            "evidence_id",
            "lanes",
            "source_digest",
            "disposition_counts",
            "cross_lane_interaction_complete",
            "adjacent_variant_complete",
            "shadow_manifest_status",
            "attestation_digest",
        ],
    ) || attestation["version"] != 1
    {
        return Err(invalid(
            "coverage attestation does not match the canonical version-1 schema",
        ));
    }
    if !attestation["evidence_id"]
        .as_str()
        .is_some_and(|id| !id.trim().is_empty())
    {
        return Err(invalid("coverage attestation requires an evidence ID"));
    }
    let lanes = attestation["lanes"]
        .as_array()
        .filter(|lanes| lanes.len() == LANES.len())
        .ok_or_else(|| invalid("coverage attestation must contain exactly three lanes"))?;
    let mut total = 0u64;
    for (lane, (id, status)) in lanes.iter().zip(LANES) {
        if !keys(lane, &["lane_id", "status", "candidate_count"])
            || lane["lane_id"] != id
            || lane["status"] != status
        {
            return Err(invalid(
                "coverage attestation lanes must use canonical IDs and statuses in order",
            ));
        }
        total = lane["candidate_count"]
            .as_u64()
            .and_then(|count| total.checked_add(count))
            .ok_or_else(|| invalid("coverage attestation candidate count is invalid"))?;
    }
    if !is_digest(&attestation["source_digest"]) {
        return Err(invalid(
            "coverage attestation source_digest must be SHA-256",
        ));
    }
    if attestation["cross_lane_interaction_complete"] != true
        || attestation["adjacent_variant_complete"] != true
    {
        return Err(invalid("coverage attestation review sweeps are incomplete"));
    }
    let shadow = &attestation["shadow_manifest_status"];
    let valid_shadow = match shadow["status"].as_str() {
        Some("valid") => {
            keys(shadow, &["status", "manifest_digest", "entry_count"])
                && is_digest(&shadow["manifest_digest"])
                && shadow["entry_count"]
                    .as_u64()
                    .is_some_and(|count| count > 0)
        }
        Some("invalid") if !approval => {
            keys(shadow, &["status", "diagnostics"])
                && shadow["diagnostics"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
        }
        _ => false,
    };
    if !valid_shadow {
        return Err(invalid(
            "coverage attestation has invalid shadow-manifest status",
        ));
    }
    let counts = &attestation["disposition_counts"];
    let sum = counts["emitted_findings"]
        .as_u64()
        .zip(counts["dismissed"].as_u64())
        .and_then(|(emitted, dismissed)| emitted.checked_add(dismissed));
    if !keys(counts, &["total", "emitted_findings", "dismissed"])
        || counts["total"].as_u64() != Some(total)
        || sum != Some(total)
    {
        return Err(invalid(
            "coverage attestation candidate and disposition counts differ",
        ));
    }
    let mut unsigned = attestation
        .as_object()
        .ok_or_else(|| invalid("coverage attestation must be an object"))?
        .clone();
    let digest = unsigned.remove("attestation_digest");
    if digest.as_ref().and_then(Value::as_str)
        != Some(canonical_digest(&Value::Object(unsigned))?.as_str())
    {
        return Err(invalid("coverage attestation digest mismatch"));
    }
    Ok(())
}
