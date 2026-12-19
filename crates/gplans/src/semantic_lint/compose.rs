//! The semantic lint composer, Python's `lint_plan_document` (semantic_lint.py:188-213).

use std::{collections::BTreeSet, path::Path};

use super::{
    SemanticLintResult, collect_unchanged_consumers, lint_dependency_resolution,
    lint_derived_carriers, lint_production_size_growth, lint_shared_target_ordering,
    lint_table_row_decomposition, lint_target_coverage,
};
use crate::document::{PlanSection, PlanSectionDetails, PlanSectionKind};

const NO_ROOT_WARNING: &str = "production-size-growth skipped: no project root";

/// Run every semantic lint over a structurally valid plan, in Python's order: per deliverable
/// section, target coverage, table-row decomposition and, with a project root, production-size
/// growth unless the section is in `completed`; then the plan-wide consumers-unchanged,
/// dependency-resolution, shared-target-ordering and derived-carrier lints.
#[must_use]
pub fn lint_plan_document(
    lines: &[&str],
    sections: &[PlanSection<'_>],
    details: &PlanSectionDetails<'_>,
    project_root: Option<&Path>,
    // Python's name. `validate_plan_file` passes the executed section ids here, never the
    // union with completed ones (_validate.py:286).
    completed: &BTreeSet<&str>,
) -> SemanticLintResult {
    let mut issues = Vec::new();
    let mut warnings = Vec::new();
    if project_root.is_none() {
        warnings.push(NO_ROOT_WARNING.to_owned());
    }
    for section in sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
    {
        // Structure validation gives every accepted deliverable a detail entry.
        let acceptance = details
            .sections
            .iter()
            .find(|detail| detail.section_id == section.section_id)
            .map_or(&[][..], |detail| detail.acceptance_items.as_slice());
        issues.extend(lint_target_coverage(lines, section, acceptance));
        issues.extend(lint_table_row_decomposition(lines, section, acceptance));
        if let Some(root) = project_root
            && !completed.contains(section.section_id)
        {
            issues.extend(lint_production_size_growth(lines, section, root));
        }
    }
    issues.extend(collect_unchanged_consumers(lines, sections, project_root).1);
    issues.extend(lint_dependency_resolution(sections));
    issues.extend(lint_shared_target_ordering(lines, sections));
    issues.extend(lint_derived_carriers(lines, sections));
    SemanticLintResult { issues, warnings }
}
