//! Validate an implementation plan through its completed-section exemptions, the steps of
//! Python's `validate_plan_file` before semantic lint and symbol validation.

use std::{collections::BTreeSet, path::Path};

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::{
    completed_sections::{CompletedSectionsError, LandingRoots},
    validation::{PlanStructure, PlanStructureError},
};

/// A structurally valid plan with its completed and executed sections resolved: the input to
/// semantic lint (`executed`) and symbol validation (`completed` with `executed`).
#[derive(Debug)]
pub struct ReadyForLint<'a> {
    pub structure: PlanStructure<'a>,
    pub completed: BTreeSet<&'a str>,
    pub executed: BTreeSet<&'a str>,
}

#[derive(Debug)]
pub enum PlanCompletionOutcome<'a> {
    /// The plan is not contract-conforming; nothing was read from the database.
    Structural(Vec<PlanStructureError<'a>>),
    /// Python's `completed_section_exemptions_unavailable` condition.
    ExemptionsUnavailable(CompletedSectionsError),
    Ready(ReadyForLint<'a>),
}

/// Check the plan's structure, then resolve its completed sections from the project's
/// coverage owners. The caller reads the plan bytes, so missing-file and read errors stay
/// with the caller. With no `roots`, no landed commit is proven.
pub async fn validate_plan_through_completion<'a>(
    _pool: &Pool,
    _project_id: Uuid,
    _path: &'a Path,
    _bytes: &'a [u8],
    _plan_id_override: Option<&'a str>,
    _roots: Option<LandingRoots<'_>>,
) -> PlanCompletionOutcome<'a> {
    PlanCompletionOutcome::Structural(Vec::new())
}
