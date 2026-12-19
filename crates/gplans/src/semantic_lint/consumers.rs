//! The consumers-unchanged lint: a deliverable's verified no-edit consumer inventory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::document::{PlanSection, PlanSectionKind};

use super::inventory::{is_unchanged_line, py_strip};
use super::{
    SemanticLintDetails, SemanticLintIssue, collect_strict_target_inventory, section_body_lines,
    unchanged_block_lines,
};

/// Python's `_UNCHANGED_ENTRY_RE` under `fullmatch`; `[\s\x1c-\x1f]` is Python's `\s`.
static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A[\s\x1c-\x1f]*[-*][\s\x1c-\x1f]+`(?P<path>[^`]+)`[\s\x1c-\x1f]+—[\s\x1c-\x1f]+",
        r"no-edit-reason:[\s\x1c-\x1f]*[^\s\x1c-\x1f].*\z"
    ))
    .expect("valid consumers-unchanged entry pattern")
});

const FORMAT_ERROR: &str = "Use - `path/to/file` — no-edit-reason: <nonempty reason>";

/// Validate each deliverable's `Consumers unchanged:` entries and return the section-local
/// inventories of valid paths plus one `consumers-unchanged` issue per invalid entry.
pub fn collect_unchanged_consumers(
    lines: &[&str],
    sections: &[PlanSection<'_>],
    project_root: Option<&Path>,
) -> (BTreeMap<String, BTreeSet<String>>, Vec<SemanticLintIssue>) {
    let deliverables: Vec<&PlanSection<'_>> = sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
        .collect();
    let edited: BTreeSet<String> = deliverables
        .iter()
        .flat_map(|section| collect_strict_target_inventory(lines, section))
        .collect();
    // Python's `Path("")` is the current directory; Rust's `canonicalize("")` fails.
    let root = project_root.map(|root| {
        if root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            root
        }
    });

    let mut inventories = BTreeMap::new();
    let mut issues = Vec::new();
    for section in deliverables {
        let mut entries = unchanged_block_lines(lines, section);
        let declared = section_body_lines(lines, section, true, true)
            .into_iter()
            .any(is_unchanged_line);
        if declared && entries.is_empty() {
            entries.push("");
        }
        let mut valid = BTreeSet::new();
        for entry in entries {
            let path = ENTRY
                .captures(entry)
                .and_then(|captures| captures.name("path"))
                .map(|path| path.as_str());
            let error = match path {
                None => Some(FORMAT_ERROR.to_owned()),
                Some(path) => entry_error(path, &edited, root),
            };
            match (error, path) {
                (Some(message), _) => issues.push(SemanticLintIssue {
                    code: "consumers-unchanged",
                    section_id: section.section_id.to_owned(),
                    message,
                    line: None,
                    details: SemanticLintDetails::ConsumersUnchanged,
                }),
                (None, Some(path)) => {
                    valid.insert(path.to_owned());
                }
                (None, None) => {}
            }
        }
        inventories.insert(section.section_id.to_owned(), valid);
    }
    (inventories, issues)
}

/// The first failing rule for a well-formed entry's path, in Python's order. The lexical gate
/// and the edit-Target conflict run before any filesystem call, which is metadata only.
fn entry_error(path: &str, edited: &BTreeSet<String>, root: Option<&Path>) -> Option<String> {
    let invalid = path.is_empty()
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
        || path.contains(['\\', ':', '*', '?', '[', ']', '#'])
        || path.starts_with('~')
        || py_strip(path) != path;
    if invalid {
        return Some(format!("Invalid repository-relative file path `{path}`"));
    }
    if edited.contains(path) {
        return Some(format!(
            "`{path}` conflicts with an edit Target in this plan"
        ));
    }
    let Some(root) = root else {
        return Some(format!(
            "Cannot verify existing consumer `{path}` without a project root"
        ));
    };
    // Python resolves both sides; any canonicalize error (missing, loop, ENAMETOOLONG) fails.
    // `Path::starts_with` compares whole components.
    let inside = root.canonicalize().is_ok_and(|canonical_root| {
        root.join(path)
            .canonicalize()
            .is_ok_and(|source| source.starts_with(&canonical_root) && source.is_file())
    });
    (!inside).then(|| format!("Consumer `{path}` must be an existing file inside the repository"))
}
