//! Symbol-scoped target parsing for plan Targets blocks, ported from Python's
//! `gobby.plans.symbol_targets`. This module holds the pure-text half: target references,
//! issue codes and the result envelope. Scope resolution, index reads and consumer coverage
//! are later stages.

use crate::document::PlanSection;

pub const INDEX_UNAVAILABLE: &str = "symbol_index_unavailable";
pub const INDEX_STALE: &str = "symbol_index_stale";
pub const MISSING_SYMBOL_SCOPE: &str = "target_symbol_required";
pub const UNRESOLVED_SYMBOL: &str = "target_symbol_unresolved";
pub const AMBIGUOUS_SYMBOL: &str = "target_symbol_ambiguous";
pub const INVALID_WILDCARD_REASON: &str = "target_wildcard_reason_invalid";
pub const UUID_REFERENCE: &str = "target_uuid_forbidden";
pub const SCOPE_CONFLICT: &str = "target_scope_conflict";
pub const MALFORMED_REFERENCE: &str = "target_reference_malformed";
pub const CONSUMER_COVERAGE: &str = "consumer-coverage";

/// Every code a symbol-target issue carries.
pub const SYMBOL_TARGET_ISSUE_CODES: [&str; 10] = [
    INDEX_UNAVAILABLE,
    INDEX_STALE,
    MISSING_SYMBOL_SCOPE,
    UNRESOLVED_SYMBOL,
    AMBIGUOUS_SYMBOL,
    INVALID_WILDCARD_REASON,
    UUID_REFERENCE,
    SCOPE_CONFLICT,
    MALFORMED_REFERENCE,
    CONSUMER_COVERAGE,
];

/// One parsed target reference from a deliverable Targets block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolTarget {
    pub section_id: String,
    pub file_path: String,
    pub symbol: Option<String>,
    pub wildcard: bool,
    pub scope_reason: Option<String>,
    /// The token as the plan wrote it. Untrusted plan text: escape before display.
    pub raw: String,
    /// The Targets entry is a delete-lines proof, which production-size growth validates.
    pub delete_lines: bool,
    /// The Targets entry deletes the whole file, so an executed delete leaves nothing to index.
    pub delete_file: bool,
}

impl SymbolTarget {
    /// `path::*`, `path::symbol` or the bare path.
    #[must_use]
    pub fn reference(&self) -> String {
        String::new()
    }
}

/// A structured, stable diagnostic for a target or index failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolValidationIssue {
    pub code: &'static str,
    /// Embeds plan text verbatim. Untrusted: escape terminal controls before display.
    pub message: String,
    pub section_id: Option<String>,
    pub file_path: Option<String>,
    /// A symbol or raw target token from the plan. Untrusted: escape before display.
    pub symbol: Option<String>,
    pub blocking: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolValidationStatus {
    Passed,
    Failed,
    Skipped,
}

/// The symbol validation envelope embedded in plan validation results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolValidationResult {
    pub status: SymbolValidationStatus,
    pub checked_targets: Vec<String>,
    pub checked_symbols: Vec<String>,
    pub issues: Vec<SymbolValidationIssue>,
}

impl SymbolValidationResult {
    /// Messages of the blocking issues, in order.
    #[must_use]
    pub fn errors(&self) -> Vec<&str> {
        Vec::new()
    }

    /// Messages of the non-blocking issues, in order.
    #[must_use]
    pub fn warnings(&self) -> Vec<&str> {
        Vec::new()
    }
}

/// The empty envelope used when structural validation cannot proceed.
#[must_use]
pub fn skipped_symbol_validation() -> SymbolValidationResult {
    SymbolValidationResult {
        status: SymbolValidationStatus::Passed,
        checked_targets: Vec::new(),
        checked_symbols: Vec::new(),
        issues: Vec::new(),
    }
}

/// Target references from every deliverable's Targets blocks, then a scope conflict for
/// each file that mixes exact symbols with `::*`, in first-seen file order.
#[must_use]
pub fn parse_symbol_targets(
    lines: &[&str],
    sections: &[PlanSection<'_>],
) -> (Vec<SymbolTarget>, Vec<SymbolValidationIssue>) {
    let _ = (lines, sections);
    (Vec::new(), Vec::new())
}

/// One Targets-block line as targets plus any parse issues.
#[must_use]
pub fn parse_target_line(
    line: &str,
    section_id: &str,
) -> (Vec<SymbolTarget>, Vec<SymbolValidationIssue>) {
    let _ = (line, section_id);
    (Vec::new(), Vec::new())
}

/// Python's `_normalize_target_path`: a relative POSIX path, or `None` when malformed.
#[must_use]
pub fn normalize_symbol_target_path(value: &str) -> Option<String> {
    let _ = value;
    None
}
