//! The daemon's plan registry and plan file behavior.

pub mod checkout;
#[cfg(unix)]
pub mod completed_sections;
pub mod completion;
pub mod coverage;
pub mod coverage_owners;
pub mod document;
pub mod expansion;
pub mod expansion_runs;
#[cfg(unix)]
pub mod guarded_files;
#[cfg(unix)]
pub mod plan_answer;
#[cfg(unix)]
pub mod plan_file;
#[cfg(unix)]
pub mod plan_validation;
pub mod registry;
pub mod review;
pub mod semantic_lint;
pub mod structure_errors;
pub mod symbol_targets;
pub mod validation;
