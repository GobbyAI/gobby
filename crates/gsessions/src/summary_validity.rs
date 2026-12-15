//! Validity checks for session summaries, ported from Python's `summary_validity.py`.

/// Openings that mark a provider failure rather than a summary.
const FAILURE_SENTINEL_PREFIXES: [&str; 11] = [
    "as an ai",
    "error:",
    "i am sorry",
    "i cannot",
    "i can't",
    "i\u{2019}m sorry",
    "i'm sorry",
    "internal server error",
    "session summary generation failed",
    "session summary unavailable",
    "unable to generate",
];
const MIN_SUMMARY_LENGTH: usize = 100;
const REQUIRED_MARKERS: [(&str, &str); 2] = [
    ("current state", "Current State"),
    ("next steps", "Next Steps"),
];
const REQUIRED_HEADINGS: [&str; 2] = ["## Current State", "## Next Steps"];
const EMPHASIS_MARKERS: [&str; 4] = ["**", "__", "*", "_"];

/// Whether `summary` is substantive and has both required sections.
pub fn is_summary_markdown_valid(summary: &str) -> bool {
    summary_markdown_validation_error(summary).is_none()
}

/// A bounded reason when `summary` is not a valid summary, as Python words it.
pub fn summary_markdown_validation_error(summary: &str) -> Option<String> {
    let stripped = summary.trim();
    let lowered = stripped.to_lowercase();
    if !stripped.is_empty()
        && FAILURE_SENTINEL_PREFIXES
            .iter()
            .any(|prefix| lowered.starts_with(prefix))
    {
        return Some("summary begins with a provider failure sentinel".into());
    }
    if stripped.chars().count() < MIN_SUMMARY_LENGTH {
        return Some(format!(
            "summary is shorter than {MIN_SUMMARY_LENGTH} characters"
        ));
    }
    let headings: Vec<String> = stripped.lines().filter_map(semantic_heading).collect();
    let missing: Vec<&str> = REQUIRED_MARKERS
        .iter()
        .filter(|(marker, _)| !headings.iter().any(|heading| heading == marker))
        .map(|(_, title)| *title)
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "summary is missing required section(s): {}",
            missing.join(", ")
        )
    })
}

/// An actionable error when a summary prompt omits its output contract.
pub fn summary_prompt_validation_error(template: &str) -> Option<String> {
    if template.trim().is_empty() {
        return Some("summary prompt template is empty".into());
    }
    let missing: Vec<&str> = REQUIRED_HEADINGS
        .iter()
        .copied()
        .filter(|heading| !template.contains(heading))
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "summary prompt must include literal required heading(s): {}",
            missing.join(", ")
        )
    })
}

/// The semantic label of a Markdown heading line, or `None` for plain prose.
fn semantic_heading(line: &str) -> Option<String> {
    let stripped = line.trim();
    // Python's `^#{1,6}\s*` takes at most six hashes and any whitespace after them.
    let hashes = stripped.bytes().take_while(|byte| *byte == b'#').count();
    let prefixed = hashes > 0;
    let mut candidate = if prefixed {
        stripped[hashes.min(6)..].trim_start()
    } else {
        stripped
    };
    candidate = candidate.trim();
    candidate = candidate.strip_suffix(':').unwrap_or(candidate).trim();
    let mut emphasized = false;
    for marker in EMPHASIS_MARKERS {
        if candidate.chars().count() > 2 * marker.len()
            && candidate.starts_with(marker)
            && candidate.ends_with(marker)
        {
            candidate = candidate[marker.len()..candidate.len() - marker.len()].trim();
            emphasized = true;
            break;
        }
    }
    if !prefixed && !emphasized {
        return None;
    }
    let candidate = candidate.strip_suffix(':').unwrap_or(candidate).trim();
    Some(candidate.to_lowercase())
}
