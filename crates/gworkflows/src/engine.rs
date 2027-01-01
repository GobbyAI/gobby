//! The native rule pass (RULE-1B): compiled-rule load and the mandatory-rule evaluation pass.
//!
//! Green 4 evaluates mandatory rules only. Tag and active-rule composition, aggregate summaries,
//! repeat feedback and recovery, and external effects are later pairs; their effect types are
//! loaded and compiled here but not executed.

mod agent_limits;
pub mod agent_tools;
pub mod allow_audit;
pub mod closure;
mod closure_helpers;
pub mod compiled;
pub mod definition_binding;
pub mod denial;
pub mod denial_count;
pub mod driver;
mod effects;
pub(crate) use effects::is_expression;
pub mod enforcement;
pub mod enforcement_completion;
pub mod eval_context;
pub mod external_commands;
#[allow(dead_code, reason = "the lifecycle assembly consumes these facts")]
mod facts;
pub use facts::reads::{
    ClaimedTaskCarriers, CleanLedgerRelease, FactReads, ForeignPathOwner, FoundWorkAssistantRow,
    FoundWorkLinkedTask, OwnershipReadError, PathOwners, StopSessionRow, UnclaimedFoundWorkRow,
};
pub use facts::{CheckoutChanges, git_changed_paths, git_conflicted_paths, read_status_paths};
mod git_lone_command;
pub mod hub_enforcement;
pub mod incomplete_step;
pub mod injected_text;
pub mod lifecycle;
pub mod mcp_injection_cache;
pub mod native_driver;
pub use native_driver::RuleHelpers;
pub mod observers;
pub mod pass;
pub use pass::config_patch::{
    ConfigPatchAuthorization, ConfigPatchVerdict, ConfigPolicyUnavailable,
};
pub mod receipt_effects;
mod selection;
pub mod shown_items;
mod skill_loading;
pub mod step_audit;
mod step_handlers;
pub mod step_reads;
pub mod step_store;
pub mod step_tools;
pub mod tool_class;

use std::fmt;

/// Why a pass could not produce a response. Both fail closed at the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassError {
    /// The definition revision or rows could not be read; no cached rules are served.
    DefinitionsUnavailable,
    /// A condition, helper or template hit its deadline or was cancelled.
    DeadlineExceeded,
    /// The event's tool input could not be normalized, so no rule can read it.
    InputUnavailable,
}

impl fmt::Display for PassError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::DefinitionsUnavailable => "rule definitions are unavailable",
            Self::DeadlineExceeded => "rule pass deadline exceeded",
            Self::InputUnavailable => "rule pass tool input could not be normalized",
        })
    }
}

impl std::error::Error for PassError {}
