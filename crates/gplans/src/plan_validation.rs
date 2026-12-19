//! Validate an implementation plan through its completed-section exemptions and semantic lint,
//! the steps of Python's `validate_plan_file` before symbol validation.

use std::{collections::BTreeSet, path::Path};

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::{
    completed_sections::{CompletedSectionsError, LandingRoots, completed_plan_sections},
    completion::SectionCompletion,
    semantic_lint::{SemanticLintResult, lint_plan_document},
    validation::{PlanStructure, PlanStructureError, validate_implementation_structure},
};

/// A structurally valid plan with its completed and executed sections resolved: the input to
/// semantic lint (`executed`) and symbol validation (`completed` with `executed`).
#[derive(Debug)]
pub struct ReadyForLint<'a> {
    pub structure: PlanStructure<'a>,
    pub completed: BTreeSet<&'a str>,
    pub executed: BTreeSet<&'a str>,
}

impl ReadyForLint<'_> {
    /// Python `validate_plan_file`'s semantic lint stage: the executed sections are exempt from
    /// the growth lint.
    #[must_use]
    pub fn semantic_lint(&self, project_root: Option<&Path>) -> SemanticLintResult {
        // `validate_plan_file` passes a root only for a non-empty project path (_validate.py:204),
        // so an empty root never reaches a filesystem call.
        let project_root = project_root.filter(|root| !root.as_os_str().is_empty());
        let structure = &self.structure;
        lint_plan_document(
            &structure.lines,
            &structure.sections,
            &structure.details,
            project_root,
            &self.executed,
        )
    }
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
    pool: &Pool,
    project_id: Uuid,
    path: &'a Path,
    bytes: &'a [u8],
    plan_id_override: Option<&'a str>,
    roots: Option<LandingRoots<'_>>,
) -> PlanCompletionOutcome<'a> {
    let structure = match validate_implementation_structure(path, bytes, plan_id_override) {
        Ok(structure) => structure,
        Err(errors) => return PlanCompletionOutcome::Structural(errors),
    };
    match completed_plan_sections(
        pool,
        project_id,
        structure.plan_id,
        &structure.details,
        roots,
    )
    .await
    {
        Ok(SectionCompletion {
            completed,
            executed,
            ..
        }) => PlanCompletionOutcome::Ready(ReadyForLint {
            structure,
            completed,
            executed,
        }),
        Err(error) => PlanCompletionOutcome::ExemptionsUnavailable(error),
    }
}
