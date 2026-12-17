use std::collections::BTreeSet;

use crate::document::PlanSectionDetails;

/// Task facts supplied by the project-scoped coverage lookup.
pub struct CoverageOwner<'a> {
    pub task_id: &'a str,
    pub project_id: &'a str,
    pub labels: &'a [&'a str],
    pub is_epic: bool,
    pub is_closed: bool,
    pub closed_reason: Option<&'a str>,
    /// The caller verified that a task commit is reachable from both checkouts.
    pub has_landed_commit: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SectionCompletion<'a> {
    pub completed: BTreeSet<&'a str>,
    pub executed: BTreeSet<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MissingCompletionIdentity;

/// Classify accepted deliverables from a complete set of supplied coverage owners.
pub fn classify_section_completion<'a>(
    _project_id: &str,
    _plan_id: &str,
    _details: &PlanSectionDetails<'a>,
    _owners: &[CoverageOwner<'_>],
) -> Result<SectionCompletion<'a>, MissingCompletionIdentity> {
    Ok(SectionCompletion::default())
}
