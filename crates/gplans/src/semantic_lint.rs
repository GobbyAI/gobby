//! Deterministic semantic lint for plan drafts, ported from Python's
//! `gobby.plans.semantic_lint`. This module holds the pure-text rules: Target inventories,
//! path normalization, target coverage and table-row decomposition, plus the plan-wide
//! dependency-resolution, shared-target-ordering and derived-carrier lints, and the
//! consumers-unchanged inventory check, and the production-size growth lint, which reads
//! target files under the project root. `lint_plan_document` composes them in Python's order.

mod compose;
mod consumers;
mod coverage;
mod delete_lines;
mod growth;
mod inventory;
pub(crate) mod ordering;
mod production_size;

pub use compose::lint_plan_document;
pub use consumers::collect_unchanged_consumers;
pub use coverage::{lint_table_row_decomposition, lint_target_coverage};
pub use delete_lines::{DeleteLinesProof, DeleteLinesProofError, parse_delete_lines_proof};
pub(crate) use delete_lines::{escape_unprintable, py_str_repr};
pub use growth::{is_delete_lines_entry, is_whole_file_delete_entry, lint_production_size_growth};
pub use inventory::{
    collect_description_target_inventory, collect_strict_target_inventory,
    collect_target_inventory, description_target_lines, find_file_paths_in_text,
    find_target_paths_in_text, normalize_file_path, normalize_target_path, section_body_lines,
    target_block_lines, unchanged_block_lines,
};
pub use ordering::{
    lint_dependency_resolution, lint_derived_carriers, lint_shared_target_ordering,
};
pub(crate) use production_size::is_hand_written_file;
pub use production_size::{
    PRODUCTION_SIZE_CEILING, PRODUCTION_SIZE_GROWTH_THRESHOLD, ProjectedDeletion, git_blob_id,
    is_production_source_path, production_line_count, project_delete_lines,
};

/// The structured details Python attaches to an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticLintDetails {
    TargetCoverage {
        missing_paths: Vec<String>,
        targets: Vec<String>,
    },
    TableRowDecomposition {
        table_data_rows: usize,
        acceptance_items: usize,
        missing_rows: usize,
    },
    UnresolvedDependency {
        reference: String,
    },
    SharedTargetOrdering {
        file_path: String,
        sections: [String; 2],
    },
    DerivedCarriers {
        triggers: Vec<String>,
        missing_carriers: Vec<String>,
    },
    /// Python attaches no details (`{}`) to a consumers-unchanged issue.
    ConsumersUnchanged,
    /// A `delete-lines` proof that does not hold; `file_path` is `None` when no target path
    /// can be recovered from the entry.
    DeleteLinesProofFailed {
        file_path: Option<String>,
        proof_error: String,
    },
    ProductionSizeGrowth {
        file_path: String,
        line_count: usize,
        threshold: usize,
        ceiling: usize,
    },
}

/// One deterministic plan-lint violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticLintIssue {
    pub code: &'static str,
    pub section_id: String,
    /// Untrusted plan text. Escape it when rendering diagnostics.
    pub message: String,
    /// The one-based line of the section heading.
    pub line: Option<usize>,
    pub details: SemanticLintDetails,
}

impl SemanticLintIssue {
    /// Python's `to_error` text, which existing callers match on.
    pub fn to_error(&self) -> String {
        let location = self
            .line
            .map_or_else(String::new, |line| format!("line {line}: "));
        format!(
            "{}: section {}: {location}{}",
            self.code, self.section_id, self.message
        )
    }
}

/// Lint issues plus the warnings for checks that were skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SemanticLintResult {
    pub issues: Vec<SemanticLintIssue>,
    pub warnings: Vec<String>,
}

impl SemanticLintResult {
    pub fn valid(&self) -> bool {
        self.issues.is_empty()
    }

    pub fn errors(&self) -> Vec<String> {
        self.issues
            .iter()
            .map(SemanticLintIssue::to_error)
            .collect()
    }
}
