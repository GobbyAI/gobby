//! Single-use teams: admission, spawn scope and membership reads over AG-5's owner ports.
//!
//! A team is the pipeline execution that admits it. Its admit step's output carries the binding,
//! and `team_id` is that execution's id. Everything here is dormant: no route, tool or job calls
//! it until its owners bind the ports and register the callers.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

pub mod admission;
pub mod records;
pub mod scope;
pub mod tree;

#[cfg(test)]
mod tests;

/// The boxed future every AG-5 port method returns.
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A named team refusal's wire code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TeamRefusalCode {
    CheckoutModeInvalid,
    TeamTabInvalid,
    TeamMissing,
    TeamCallerInvalid,
    TeamTaskUnknown,
    TeamTaskClosed,
    TeamTaskNotActionable,
    PodOptionsInvalid,
    ReviewerRefused,
    ReviewerMismatch,
    TeamBindingDrift,
    TeamBranchTaken,
    TeamExists,
    CheckoutModeEpic,
    MainCheckoutUnavailable,
    TeamTreeFailed,
    TeamTreeMissing,
    TeamOverlap,
    TeamRecordInvalid,
    TeamClosed,
    TeamTreeFixed,
    TeamTaskMismatch,
    TeamTreeMismatch,
    TeamTreeRequired,
    TeamAdmissionIncomplete,
    TeamBindingUnreadable,
    PodParentInvalid,
    TeamHeld,
    PodLeafClaimed,
    PodLeafBlocked,
    TeamNotPod,
    PodParentMismatch,
}

impl TeamRefusalCode {
    /// The code as the wire carries it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CheckoutModeInvalid => "checkout_mode_invalid",
            Self::TeamTabInvalid => "team_tab_invalid",
            Self::TeamMissing => "team_missing",
            Self::TeamCallerInvalid => "team_caller_invalid",
            Self::TeamTaskUnknown => "team_task_unknown",
            Self::TeamTaskClosed => "team_task_closed",
            Self::TeamTaskNotActionable => "team_task_not_actionable",
            Self::PodOptionsInvalid => "pod_options_invalid",
            Self::ReviewerRefused => "reviewer_refused",
            Self::ReviewerMismatch => "reviewer_mismatch",
            Self::TeamBindingDrift => "team_binding_drift",
            Self::TeamBranchTaken => "team_branch_taken",
            Self::TeamExists => "team_exists",
            Self::CheckoutModeEpic => "checkout_mode_epic",
            Self::MainCheckoutUnavailable => "main_checkout_unavailable",
            Self::TeamTreeFailed => "team_tree_failed",
            Self::TeamTreeMissing => "team_tree_missing",
            Self::TeamOverlap => "team_overlap",
            Self::TeamRecordInvalid => "team_record_invalid",
            Self::TeamClosed => "team_closed",
            Self::TeamTreeFixed => "team_tree_fixed",
            Self::TeamTaskMismatch => "team_task_mismatch",
            Self::TeamTreeMismatch => "team_tree_mismatch",
            Self::TeamTreeRequired => "team_tree_required",
            Self::TeamAdmissionIncomplete => "team_admission_incomplete",
            Self::TeamBindingUnreadable => "team_binding_unreadable",
            Self::PodParentInvalid => "pod_parent_invalid",
            Self::TeamHeld => "team_held",
            Self::PodLeafClaimed => "pod_leaf_claimed",
            Self::PodLeafBlocked => "pod_leaf_blocked",
            Self::TeamNotPod => "team_not_pod",
            Self::PodParentMismatch => "pod_parent_mismatch",
        }
    }
}

/// A named refusal: the wire code and the message the caller sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamRefusal {
    pub code: TeamRefusalCode,
    pub message: String,
}

impl TeamRefusal {
    pub fn new(code: TeamRefusalCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// A named refusal as a team operation's failure.
pub(crate) fn refuse<T>(code: TeamRefusalCode, message: impl Into<String>) -> Result<T, TeamError> {
    Err(TeamError::Refused(TeamRefusal::new(code, message)))
}

impl fmt::Display for TeamRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// A storage or transport failure behind a port. It carries no detail: owners log their own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TeamReadFailure;

impl fmt::Display for TeamReadFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("team store read failed")
    }
}

/// A team operation's failure: a named refusal, or a port failure that never reads as a pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TeamError {
    Refused(TeamRefusal),
    Read(TeamReadFailure),
}

impl From<TeamRefusal> for TeamError {
    fn from(refusal: TeamRefusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<TeamReadFailure> for TeamError {
    fn from(failure: TeamReadFailure) -> Self {
        Self::Read(failure)
    }
}
