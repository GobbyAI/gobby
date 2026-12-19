//! The text of structural plan errors. Not ported yet: every answer is empty.

use std::path::Path;

use crate::validation::PlanStructureError;

/// The `errors` list for a plan that failed the structural stage.
pub fn structural_errors(_plan_path: &Path, _errors: &[PlanStructureError<'_>]) -> Vec<String> {
    Vec::new()
}
