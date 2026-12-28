use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{EvidenceError, sha256};
use crate::document::{collect_headings, compute_fence_mask, split_plan_lines};

const PREAMBLE: &str = "__preamble__";
const MUTABLE: &[&str] = &["Task Mapping", "M1", "V1"];
static HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^#{2,6}[ \t]+(?P<title>.*?)(?:[ \t]+#+[ \t]*)?$").expect("review heading regex")
});

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SectionHash {
    pub section_id: String,
    pub section_hash: String,
}

/// Hash the preamble and all unfenced headings with the original byte separators.
pub fn build_section_manifest(snapshot: &[u8]) -> Result<Vec<SectionHash>, EvidenceError> {
    let text = std::str::from_utf8(snapshot)
        .map_err(|_| EvidenceError::refusal("invalid_plan_encoding", "plan must be valid UTF-8"))?;
    let lines = split_plan_lines(text);
    if compute_fence_mask(&lines).1.is_some() {
        return Err(EvidenceError::refusal(
            "invalid_plan_fence",
            "plan contains an unclosed fence",
        ));
    }
    let mut sections = vec![(0, PREAMBLE.to_owned())];
    let mut seen = BTreeSet::from([PREAMBLE.to_owned()]);
    for heading in collect_headings(&lines) {
        let Some(captures) = HEADING.captures(heading.raw) else {
            continue;
        };
        let key = heading.section_id.map_or_else(
            || {
                captures["title"]
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            },
            str::to_owned,
        );
        if key.is_empty() || key == PREAMBLE {
            return Err(EvidenceError::refusal(
                "invalid_heading",
                "review manifest heading is empty or reserved",
            ));
        }
        if !seen.insert(key.clone()) {
            return Err(EvidenceError::with_details(
                "duplicate_manifest_key",
                "plan review section identity is duplicated",
                json!({"manifest_key": key}),
            ));
        }
        let offset = heading.raw.as_ptr().addr() - text.as_ptr().addr();
        sections.push((offset, key));
    }
    sections.push((snapshot.len(), String::new()));
    Ok(sections
        .windows(2)
        .map(|pair| SectionHash {
            section_id: pair[0].1.clone(),
            section_hash: sha256(&snapshot[pair[0].0..pair[1].0]),
        })
        .collect())
}

pub fn changed_reviewed_sections(before: &[SectionHash], after: &[SectionHash]) -> Vec<String> {
    fn reviewed(sections: &[SectionHash]) -> BTreeMap<&str, &str> {
        sections
            .iter()
            .filter(|section| !MUTABLE.contains(&section.section_id.as_str()))
            .map(|section| (section.section_id.as_str(), section.section_hash.as_str()))
            .collect()
    }
    let before = reviewed(before);
    let after = reviewed(after);
    before
        .keys()
        .chain(after.keys())
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|id| before.get(id) != after.get(id))
        .map(str::to_owned)
        .collect()
}

pub fn verify_reviewed(captured: &[SectionHash], current: &[u8]) -> Result<(), EvidenceError> {
    let changed = changed_reviewed_sections(captured, &build_section_manifest(current)?);
    if changed.is_empty() {
        return Ok(());
    }
    Err(EvidenceError::with_details(
        "stale_plan_evidence",
        "reviewed plan sections changed",
        json!({"changed_sections": changed}),
    ))
}
