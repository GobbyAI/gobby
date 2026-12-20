//! Reading a plan file inside its project checkout.

use std::path::Path;

use crate::plan_answer::PlanFileOutcome;

/// Read the plan file at `plan_path` inside `checkout_root`.
pub fn read_plan_file(
    _checkout_root: &Path,
    _plan_path: &Path,
) -> Result<Vec<u8>, PlanFileOutcome<'static>> {
    Ok(Vec::new())
}
