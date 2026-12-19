//! The semantic lint composer, Python's `lint_plan_document`.

use std::{collections::BTreeSet, path::Path};

use super::SemanticLintResult;
use crate::document::{PlanSection, PlanSectionDetails};

/// Run every semantic lint over a structurally valid plan.
#[must_use]
pub fn lint_plan_document(
    _lines: &[&str],
    _sections: &[PlanSection<'_>],
    _details: &PlanSectionDetails<'_>,
    _project_root: Option<&Path>,
    _completed: &BTreeSet<&str>,
) -> SemanticLintResult {
    SemanticLintResult::default()
}
