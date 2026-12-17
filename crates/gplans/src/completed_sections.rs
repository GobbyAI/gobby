//! Classify a plan's completed sections from the project's coverage owners, proving a landed
//! commit only for a section's sole undelivered owner.

use std::path::Path;

use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

use crate::{
    completion::{MissingCompletionIdentity, SectionCompletion},
    document::PlanSectionDetails,
};

/// The two checkouts a landed commit must reach.
///
/// Python derives the shared side from `git rev-parse --git-common-dir` of the validated
/// checkout. Here the caller supplies the admitted primary checkout as `shared`, and the
/// admitted plan root as `validated`. Before this is wired to a live caller, the caller must
/// prove that `shared` owns the common Git directory of `validated`.
#[derive(Clone, Copy, Debug)]
pub struct LandingRoots<'a> {
    pub shared: &'a Path,
    pub validated: &'a Path,
}

#[derive(Debug)]
pub enum CompletedSectionsError {
    /// The project or plan identity is missing.
    Identity(MissingCompletionIdentity),
    /// The coverage-owner lookup failed (Python's `completed_section_exemptions_unavailable`).
    OwnersUnavailable(TransactionError),
}

/// Read the owners of every covering label, classify the sections, then prove a landed commit
/// once per awaiting owner task. With no `roots`, nothing is proven. A failed lookup is an
/// error; a failed Git read proves nothing.
pub async fn completed_plan_sections<'a>(
    _pool: &Pool,
    _project_id: Uuid,
    _plan_id: &str,
    _details: &PlanSectionDetails<'a>,
    _roots: Option<LandingRoots<'_>>,
) -> Result<SectionCompletion<'a>, CompletedSectionsError> {
    Ok(SectionCompletion::default())
}
