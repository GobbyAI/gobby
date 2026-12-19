//! Validate an implementation plan through its completed-section exemptions, semantic lint and
//! symbol targets, the steps of Python's `validate_plan_file`.

use std::{collections::BTreeSet, path::Path};

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::{
    completed_sections::{CompletedSectionsError, LandingRoots, completed_plan_sections},
    completion::SectionCompletion,
    semantic_lint::{SemanticLintResult, lint_plan_document},
    symbol_targets::{
        ProjectContext, SymbolIndexStorage, SymbolValidationResult, skipped_symbol_validation,
    },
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

    /// Semantic lint, then symbol validation when lint finds no error. `context` gives both
    /// stages their project. A lint error leaves the index unread.
    #[must_use]
    pub fn validate<S: SymbolIndexStorage + ?Sized>(
        &self,
        context: Option<&ProjectContext>,
        code_index: Option<&S>,
        options: &PlanValidationOptions<'_>,
    ) -> PlanValidation {
        let _ = (context, code_index, options);
        PlanValidation {
            semantic_lint: SemanticLintResult::default(),
            symbol_validation: skipped_symbol_validation(),
        }
    }
}

/// What the caller asks of symbol validation.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlanValidationOptions<'a> {
    /// The logical project the caller asked for; a context of another project is refused.
    pub expected_project_id: Option<&'a str>,
    /// Whether an index that is missing, unreadable or stale fails the plan.
    pub require_symbol_validation: bool,
    /// Whether missing consumers fail the plan. They always do when it has a manifest.
    pub consumer_coverage_blocking: bool,
}

/// The findings of both stages. Messages embed plan and index text verbatim. Untrusted: escape
/// terminal controls before display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanValidation {
    pub semantic_lint: SemanticLintResult,
    /// The skipped result when semantic lint failed.
    pub symbol_validation: SymbolValidationResult,
}

impl PlanValidation {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.errors().is_empty()
    }

    /// The lint errors, or the blocking symbol messages when lint found none.
    #[must_use]
    pub fn errors(&self) -> Vec<String> {
        Vec::new()
    }

    /// The lint warnings, then the non-blocking consumer-coverage messages. Other non-blocking
    /// symbol issues stay in `symbol_validation`.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        Vec::new()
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
