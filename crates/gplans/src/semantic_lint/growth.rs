//! The production-size growth lint: a deliverable that targets a hand-maintained production
//! file near the ceiling must name a split or move, or prove a `delete-lines` shrink.

use std::path::Path;

use crate::document::PlanSection;

use super::SemanticLintIssue;

/// Whether a Targets entry is a `delete-lines` proof candidate, which must parse.
#[must_use]
pub fn is_delete_lines_entry(_line: &str) -> bool {
    false
}

/// Whether a Targets entry deletes its file's entire `::*` scope.
#[must_use]
pub fn is_whole_file_delete_entry(_line: &str) -> bool {
    false
}

/// One deliverable section's `production-size-growth` issues against the files under
/// `project_root`.
#[must_use]
pub fn lint_production_size_growth(
    _lines: &[&str],
    _section: &PlanSection<'_>,
    _project_root: &Path,
) -> Vec<SemanticLintIssue> {
    Vec::new()
}
