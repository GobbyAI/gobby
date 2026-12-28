use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};

use super::{
    EvidenceError, LANES, canonical_digest, envelope::is_digest, sha256, store::ReviewEvidence,
};
use crate::document::PlanSectionKind;
use crate::guarded_files::{FileError, PlanFolder};
use crate::semantic_lint::collect_target_inventory;
use crate::validation::PlanStructure;

pub fn complexity(structure: &PlanStructure<'_>, changed_sections: usize) -> Value {
    let targets = structure
        .sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
        .flat_map(|section| collect_target_inventory(&structure.lines, section))
        .collect::<BTreeSet<_>>();
    let acceptance = structure
        .details
        .sections
        .iter()
        .map(|section| section.acceptance_items.len())
        .sum::<usize>();
    let parallel = structure.deliverable_count >= 8
        || acceptance >= 24
        || targets.len() >= 12
        || changed_sections >= 4;
    json!({
        "mode": if parallel {"parallel"} else {"sequential"},
        "counts": {"deliverables": structure.deliverable_count, "acceptance_items": acceptance,
                   "target_files": targets.len(), "changed_sections": changed_sections},
        "thresholds": {"deliverables": 8, "acceptance_items": 24, "target_files": 12, "changed_sections": 4},
        "lanes": LANES.map(|(id, _)| id),
        "max_workers": if parallel {3} else {0}
    })
}

/// Check all lanes, rehash the cited files, and bind the attestation to the immutable row.
pub fn coverage_attestation(
    record: &ReviewEvidence,
    folder: &PlanFolder,
    structure: &PlanStructure<'_>,
    submission: &Value,
    derived_entries: Result<Vec<Value>, Value>,
) -> Result<Value, EvidenceError> {
    let sections = structure
        .sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
        .map(|section| section.section_id)
        .collect::<BTreeSet<_>>();
    let mut sources = BTreeMap::new();
    let mut candidates = BTreeSet::new();
    let lanes = validate_lanes(
        &submission["lane_results"],
        &sections,
        &mut sources,
        &mut candidates,
    )?;
    let counts = validate_dispositions(&submission["candidate_dispositions"], &candidates)?;
    let shadow = shadow_summary(&submission["shadow_manifest_status"], derived_entries)?;
    for (path, digest) in &sources {
        let bytes = folder
            .read_review_source(Path::new(path))
            .map_err(|error| match error {
                FileError::Missing(_) | FileError::Changed => source_drift(path),
                _ => EvidenceError::refusal(
                    "invalid_source_path",
                    "source citation is unavailable in the checkout",
                ),
            })?;
        if sha256(&bytes) != *digest {
            return Err(source_drift(path));
        }
    }
    let source_digest =
        canonical_digest(&json!({"plan_hash": record.plan_hash, "sources": sources}))?;
    let mut attestation = json!({
        "version": 1, "evidence_id": record.id.to_string(), "lanes": lanes,
        "source_digest": source_digest, "disposition_counts": counts,
        "cross_lane_interaction_complete": true, "adjacent_variant_complete": true,
        "shadow_manifest_status": shadow,
    });
    attestation["attestation_digest"] = json!(canonical_digest(&attestation)?);
    Ok(attestation)
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn strings(value: &Value) -> Option<Vec<&str>> {
    let values = value
        .as_array()?
        .iter()
        .map(|value| value.as_str().filter(|text| !text.is_empty()))
        .collect::<Option<Vec<_>>>()?;
    let unique = values.iter().copied().collect::<BTreeSet<_>>();
    (values.len() == unique.len()).then_some(values)
}

fn validate_lanes<'a>(
    raw: &'a Value,
    sections: &BTreeSet<&str>,
    sources: &mut BTreeMap<&'a str, &'a str>,
    candidates: &mut BTreeSet<&'a str>,
) -> Result<Vec<Value>, EvidenceError> {
    let invalid = || {
        EvidenceError::refusal(
            "invalid_lane_results",
            "lane results must contain each canonical review lane exactly once",
        )
    };
    let raw = raw
        .as_array()
        .filter(|lanes| lanes.len() == LANES.len())
        .ok_or_else(invalid)?;
    let mut result = Vec::with_capacity(raw.len());
    for (id, status) in LANES {
        let mut selected = raw.iter().filter(|lane| lane["lane_id"] == id);
        let lane = selected
            .next()
            .filter(|lane| lane["status"] == status)
            .ok_or_else(invalid)?;
        if selected.next().is_some() {
            return Err(invalid());
        }
        if !strings(&lane["section_ids_checked"]).is_some_and(|checked| {
            checked.len() == sections.len()
                && checked.into_iter().collect::<BTreeSet<_>>() == *sections
        }) {
            return Err(EvidenceError::refusal(
                "invalid_section_ids",
                "review lane did not cover every deliverable section",
            ));
        }
        citations(&lane["source_citations"], sources)?;
        let issues = lane["candidate_issues"].as_array().ok_or_else(invalid)?;
        for issue in issues {
            let key = candidate(issue, sections, sources)?;
            if !candidates.insert(key) {
                return Err(EvidenceError::refusal(
                    "duplicate_candidate",
                    "candidate ID is duplicated",
                ));
            }
        }
        result.push(json!({"lane_id": id, "status": status, "candidate_count": issues.len()}));
    }
    Ok(result)
}

fn candidate<'a>(
    value: &'a Value,
    sections: &BTreeSet<&str>,
    sources: &mut BTreeMap<&'a str, &'a str>,
) -> Result<&'a str, EvidenceError> {
    let invalid = || {
        EvidenceError::refusal(
            "invalid_candidate",
            "candidate issue does not match the required fields",
        )
    };
    let key = nonempty(&value["candidate_id"]).ok_or_else(invalid)?;
    if value.as_object().is_none_or(|fields| fields.len() != 7)
        || nonempty(&value["violated_invariant"]).is_none()
        || nonempty(&value["suggested_fix"]).is_none()
        || !value["confidence"]
            .as_f64()
            .is_some_and(|n| (0.0..=1.0).contains(&n))
        || strings(&value["adjacent_sites_checked"]).is_none()
    {
        return Err(invalid());
    }
    if !strings(&value["section_ids"]).is_some_and(|ids| {
        let unique = ids.iter().copied().collect::<BTreeSet<_>>();
        !ids.is_empty() && ids.len() == unique.len() && unique.is_subset(sections)
    }) {
        return Err(EvidenceError::refusal(
            "invalid_section_ids",
            "candidate issue references an unknown or empty section set",
        ));
    }
    citations(&value["source_citations"], sources)?;
    Ok(key)
}

fn citations<'a>(
    raw: &'a Value,
    sources: &mut BTreeMap<&'a str, &'a str>,
) -> Result<(), EvidenceError> {
    let invalid = || {
        EvidenceError::refusal(
            "invalid_source_citation",
            "source citation must name a path and SHA-256 with a valid optional span",
        )
    };
    let items = raw
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or_else(invalid)?;
    for item in items {
        let object = item.as_object().ok_or_else(invalid)?;
        let path = nonempty(&item["path"]).ok_or_else(invalid)?;
        let digest = item["sha256"]
            .as_str()
            .filter(|_| is_digest(&item["sha256"]))
            .ok_or_else(invalid)?;
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "path" | "sha256" | "line_start" | "line_end"))
        {
            return Err(invalid());
        }
        let start = item.get("line_start").filter(|value| !value.is_null());
        let end = item.get("line_end").filter(|value| !value.is_null());
        if start.is_some_and(|value| !value.as_u64().is_some_and(|line| line > 0))
            || end.is_some_and(|value| !value.as_u64().is_some_and(|line| line > 0))
            || end
                .and_then(Value::as_u64)
                .zip(start.and_then(Value::as_u64))
                .is_some_and(|(high, low)| high < low)
        {
            return Err(invalid());
        }
        if sources
            .insert(path, digest)
            .is_some_and(|prior| prior != digest)
        {
            return Err(source_drift(path));
        }
    }
    Ok(())
}

fn source_drift(path: &str) -> EvidenceError {
    EvidenceError::retry(
        "source_drift",
        "cited source changed during review",
        json!({"paths": [path]}),
    )
}

fn validate_dispositions(raw: &Value, candidates: &BTreeSet<&str>) -> Result<Value, EvidenceError> {
    if raw["cross_lane_interaction_complete"] != true || raw["adjacent_variant_complete"] != true {
        return Err(EvidenceError::refusal(
            "incomplete_dispositions",
            "both review sweeps must be complete",
        ));
    }
    let invalid = || {
        EvidenceError::refusal(
            "invalid_dispositions",
            "each candidate requires one disposition with a reason",
        )
    };
    let items = raw["items"].as_array().ok_or_else(invalid)?;
    let mut seen = BTreeSet::new();
    let mut findings = BTreeSet::new();
    let mut dismissed = 0;
    for item in items {
        let key = nonempty(&item["candidate_id"]).ok_or_else(invalid)?;
        if !candidates.contains(key) || !seen.insert(key) || nonempty(&item["reason"]).is_none() {
            return Err(invalid());
        }
        match item["disposition"].as_str() {
            Some("dismissed") => dismissed += 1,
            Some("emitted_finding") => {
                let finding = nonempty(&item["finding_id"]).ok_or_else(invalid)?;
                if !findings.insert(finding) {
                    return Err(EvidenceError::refusal(
                        "duplicate_finding",
                        "finding ID is duplicated",
                    ));
                }
            }
            _ => return Err(invalid()),
        }
    }
    if seen != *candidates {
        return Err(EvidenceError::refusal(
            "undisposed_candidates",
            "every candidate requires a disposition",
        ));
    }
    Ok(json!({"total": seen.len(), "emitted_findings": findings.len(), "dismissed": dismissed}))
}

fn shadow_summary(
    submitted: &Value,
    entries: Result<Vec<Value>, Value>,
) -> Result<Value, EvidenceError> {
    let invalid = || {
        EvidenceError::refusal(
            "invalid_shadow_manifest",
            "shadow_manifest_status.routing_decisions must be an object",
        )
    };
    let mut submitted = submitted.as_object().cloned().ok_or_else(invalid)?;
    let routing = submitted
        .get("routing_decisions")
        .filter(|value| value.is_object())
        .cloned()
        .ok_or_else(invalid)?;
    if submitted.get("ok").is_some_and(|flag| flag == true) {
        submitted.remove("ok");
    }
    let mut summary = match entries {
        Ok(entries) => {
            let length = entries.len();
            let digest = canonical_digest(&Value::Array(entries.clone()))?;
            let data = json!({"status": "valid", "manifest_digest": digest, "entry_count": length});
            let mut compact = data.clone();
            compact["routing_decisions"] = routing.clone();
            let mut full = compact.clone();
            full["manifest_entries"] = Value::Array(entries);
            let submitted = Value::Object(submitted);
            if submitted != compact && submitted != full {
                return Err(shadow_mismatch());
            }
            return Ok(data);
        }
        Err(diagnostics) => json!({"status": "invalid", "diagnostics": diagnostics}),
    };
    summary["routing_decisions"] = routing;
    if Value::Object(submitted) != summary {
        return Err(shadow_mismatch());
    }
    Ok(json!({"status": "invalid", "diagnostics": summary["diagnostics"]}))
}

fn shadow_mismatch() -> EvidenceError {
    EvidenceError::refusal(
        "shadow_manifest_mismatch",
        "shadow_manifest_status differs from canonical derivation",
    )
}
