//! The native rule pass (RULE-1B): compiled-rule load and the mandatory-rule evaluation pass.
//!
//! Green 4 evaluates mandatory rules only. Tag and active-rule composition, aggregate summaries,
//! repeat feedback and recovery, and external effects are later pairs; their effect types are
//! loaded and compiled here but not executed.

pub mod compiled;
mod effects;
pub mod pass;
mod selection;
pub mod tool_class;

use std::fmt;

/// Why a pass could not produce a response. Both fail closed at the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassError {
    /// The definition revision or rows could not be read; no cached rules are served.
    DefinitionsUnavailable,
    /// A condition, helper or template hit its deadline or was cancelled.
    DeadlineExceeded,
}

impl fmt::Display for PassError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::DefinitionsUnavailable => "rule definitions are unavailable",
            Self::DeadlineExceeded => "rule pass deadline exceeded",
        })
    }
}

impl std::error::Error for PassError {}
