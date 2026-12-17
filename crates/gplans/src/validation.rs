use std::{collections::BTreeMap, path::Path};

use crate::document::{
    PlanDecodingError, PlanIdentityError, PlanManifestError, PlanManifestInvariantError,
    PlanOutlineError, PlanSectionDetailError,
};

#[derive(Debug, PartialEq, Eq)]
pub struct PlanStructure<'a> {
    pub plan_id: &'a str,
    /// Titles keyed by decimal phase number with leading zeros removed.
    pub phases: BTreeMap<&'a str, String>,
    pub deliverable_count: usize,
}

#[derive(Debug)]
pub enum PlanStructureError<'a> {
    Decode(PlanDecodingError),
    UnclosedFence { line: usize },
    Identity(PlanIdentityError<'a>),
    Outline(PlanOutlineError<'a>),
    Detail(PlanSectionDetailError<'a>),
    Manifest(PlanManifestError),
    ManifestInvariant(PlanManifestInvariantError),
    MissingPlanId { line: usize },
    NoDeliverables,
    NoPhases,
}

/// Run the structural stage of implementation plan draft validation on supplied bytes.
pub fn validate_implementation_structure<'a>(
    _path: &'a Path,
    _bytes: &'a [u8],
    _plan_id_override: Option<&'a str>,
) -> Result<PlanStructure<'a>, Vec<PlanStructureError<'a>>> {
    Err(vec![PlanStructureError::NoDeliverables])
}
