//! Python's consumer-coverage stage (`_validate_consumer_coverage` and its helpers,
//! symbol_targets.py:615-734). RED stub: every function answers a wrong value on purpose.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use super::{
    CONSUMER_COVERAGE, SymbolTarget, SymbolValidationIssue,
    scope::{SymbolIndexStorage, SymbolValidationScope},
};

/// Python's `_validate_consumer_coverage`.
pub fn validate_consumer_coverage<S: SymbolIndexStorage + ?Sized>(
    _storage: &S,
    _scope: &SymbolValidationScope,
    _targets: &[SymbolTarget],
    _unchanged: &BTreeMap<String, BTreeSet<String>>,
    _blocking: bool,
) -> Vec<SymbolValidationIssue> {
    vec![consumer_coverage_skipped("not implemented")]
}

/// Python's `_consumer_coverage_skip_reason`.
pub fn consumer_coverage_skip_reason(
    _indexed_root: Option<&str>,
    _project_root: &Path,
    _issues: &[SymbolValidationIssue],
) -> Option<String> {
    Some("not implemented".to_owned())
}

/// Python's `_consumer_coverage_skipped`.
pub fn consumer_coverage_skipped(_reason: &str) -> SymbolValidationIssue {
    SymbolValidationIssue {
        code: CONSUMER_COVERAGE,
        message: "not implemented".to_owned(),
        section_id: None,
        file_path: None,
        symbol: None,
        blocking: true,
    }
}
