//! The JSON answer of plan validation, as Python's `validate_plan_file` builds it.

use std::path::Path;

use serde_json::Value;

use crate::{
    completed_sections::CompletedSectionsError,
    plan_validation::PlanValidation,
    validation::{PlanStructure, PlanStructureError},
};

/// How far the validation of one plan file came.
#[derive(Debug)]
pub enum PlanFileOutcome<'a> {
    NotFound,
    /// The plan file exists, but reading it failed.
    Unreadable,
    Structural(&'a [PlanStructureError<'a>]),
    ExemptionsUnavailable(&'a CompletedSectionsError),
    Validated(&'a PlanStructure<'a>, &'a PlanValidation),
}

/// The answer for one plan file.
#[must_use]
pub fn plan_answer(_plan_path: &Path, _outcome: &PlanFileOutcome<'_>) -> Value {
    Value::Null
}
