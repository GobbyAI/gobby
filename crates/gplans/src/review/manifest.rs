use std::path::Path;

use serde_json::Value;

use super::{EvidenceError, build_section_manifest};
use crate::document::{collect_headings, split_plan_lines};
use crate::validation::validate_implementation_structure;

/// Replace or append M1 in memory and validate the resulting plan before returning bytes.
pub fn render_manifest(
    path: &Path,
    snapshot: &[u8],
    entries: &[Value],
) -> Result<Vec<u8>, EvidenceError> {
    build_section_manifest(snapshot)?;
    let text = std::str::from_utf8(snapshot)
        .map_err(|_| EvidenceError::refusal("invalid_plan_encoding", "plan must be valid UTF-8"))?;
    let headings = collect_headings(&split_plan_lines(text));
    let mut body = text;
    if let Some(position) = headings
        .iter()
        .position(|heading| heading.section_id == Some("M1"))
    {
        if position + 1 != headings.len() {
            return Err(EvidenceError::refusal(
                "invalid_manifest",
                "M1 Task Manifest must be the final plan section",
            ));
        }
        let start = headings[position].raw.as_ptr().addr() - text.as_ptr().addr();
        body = &text[..start];
    }
    let yaml = serde_yaml::to_string(entries).map_err(|_| {
        EvidenceError::refusal(
            "invalid_manifest",
            "the derived task manifest could not be encoded",
        )
    })?;
    let rendered = format!(
        "{}\n\n## M1 Task Manifest\n`kind: manifest`\n\n```yaml\n{}\n```\n",
        body.trim_end(),
        yaml.trim_end(),
    )
    .into_bytes();
    validate_implementation_structure(path, &rendered, None).map_err(|_| {
        EvidenceError::refusal(
            "invalid_plan_snapshot",
            "rendered task manifest failed plan validation",
        )
    })?;
    Ok(rendered)
}
