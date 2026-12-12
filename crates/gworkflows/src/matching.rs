//! Matching primitives for rule evaluation.

#[allow(
    dead_code,
    reason = "navigation classification and annotation serve the dormant canonical normalization"
)]
pub(crate) mod navigation;
pub mod patterns;
pub mod selectors;

pub use crate::normalize::command_match::environment::command_sets_environment;
#[cfg(feature = "test-support")]
pub use crate::normalize::command_match::probes as command_probes;
pub use crate::normalize::command_match::subjects::{LanguageBodies, executable_command_subjects};
pub use crate::normalize::command_match::{
    CommandPatterns, CommandSelection, PatternSearch, command_patterns_match,
    command_patterns_match_with,
};
