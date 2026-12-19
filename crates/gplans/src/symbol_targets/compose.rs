//! Python's `validate_symbol_targets` (symbol_targets.py:185-310, with its helpers at
//! :748-806): runs the parsing, scope, per-file and consumer-coverage stages in order and
//! settles the overall status. It opens no file itself and logs nothing.

use std::collections::HashSet;

use super::{
    SymbolValidationResult,
    scope::{ProjectContext, SymbolIndexStorage},
    skipped_symbol_validation,
};
use crate::document::PlanSection;

/// How one validation run treats what it finds.
#[derive(Debug, Clone, Copy)]
pub struct SymbolValidationOptions<'a> {
    /// The logical project the caller asked for; a context of another project is refused.
    pub expected_project_id: Option<&'a str>,
    /// Whether an index that is missing, unreadable or stale fails the plan.
    pub required: bool,
    pub consumer_coverage_blocking: bool,
    /// Completed and executed section ids together, unlike semantic lint, which takes the
    /// executed ids only.
    pub completed_section_ids: &'a HashSet<String>,
}

/// Validates the plan's targets against the project's code index. `None` for `code_index`
/// means the caller has no index to offer.
///
/// RED stub: validates nothing.
#[must_use]
pub fn validate_symbol_targets<S: SymbolIndexStorage + ?Sized>(
    _lines: &[&str],
    _sections: &[PlanSection<'_>],
    _context: Option<&ProjectContext>,
    _code_index: Option<&S>,
    _options: &SymbolValidationOptions<'_>,
) -> SymbolValidationResult {
    skipped_symbol_validation()
}
