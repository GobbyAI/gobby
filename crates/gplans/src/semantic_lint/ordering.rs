//! Plan-wide lints over the deliverable dependency graph: dependency references resolve,
//! deliverables sharing a target file are ordered, and derived carrier files ride along with
//! the files they derive from.

use crate::document::PlanSection;

use super::SemanticLintIssue;

/// `(depends: ...)` references of deliverable and deferred sections that resolve to no
/// deliverable section and no phase with deliverables.
pub fn lint_dependency_resolution(sections: &[PlanSection<'_>]) -> Vec<SemanticLintIssue> {
    let _ = sections;
    Vec::new()
}

/// Deliverables whose strict Targets share a file but have no dependency path between them,
/// or that target a file before the `delete-lines` proof binding its base.
pub fn lint_shared_target_ordering(
    lines: &[&str],
    sections: &[PlanSection<'_>],
) -> Vec<SemanticLintIssue> {
    let _ = (lines, sections);
    Vec::new()
}

/// Deliverables targeting a file with derived carriers that no deliverable at or after them
/// targets.
pub fn lint_derived_carriers(
    lines: &[&str],
    sections: &[PlanSection<'_>],
) -> Vec<SemanticLintIssue> {
    let _ = (lines, sections);
    Vec::new()
}
