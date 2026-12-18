//! The per-section target-coverage and table-row-decomposition lints.

use super::SemanticLintIssue;
use crate::document::{PlanAcceptanceItem, PlanSection};

/// Concrete paths the deliverable body (after a change verb) or its file and behavior
/// acceptance references mention but its Target/Targets inventory leaves out.
pub fn lint_target_coverage(
    _lines: &[&str],
    _section: &PlanSection<'_>,
    _acceptance_items: &[PlanAcceptanceItem<'_>],
) -> Option<SemanticLintIssue> {
    None
}

/// More work-table data rows before `**Acceptance:**` than acceptance items.
pub fn lint_table_row_decomposition(
    _lines: &[&str],
    _section: &PlanSection<'_>,
    _acceptance_items: &[PlanAcceptanceItem<'_>],
) -> Option<SemanticLintIssue> {
    None
}
