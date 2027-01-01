//! Conditional advance of the terminal checkout's planned branch.

use std::path::Path;

use super::{CheckpointCommit, CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects};

/// The full planned ref name and the object ID recorded before staging.
#[derive(Debug)]
pub struct TerminalBranchUpdate<'a> {
    reference: &'a str,
    expected: &'a CheckpointCommit,
}

impl<'a> TerminalBranchUpdate<'a> {
    pub fn new(reference: &'a str, expected: &'a CheckpointCommit) -> Self {
        Self {
            reference,
            expected,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TerminalBranchError {
    #[error("terminal branch update is unavailable")]
    Unavailable,
    #[error("terminal checkout no longer matches its planned branch or tip")]
    Conflict,
    #[error("terminal branch update could not be confirmed")]
    CommitUncertain,
}

impl CheckpointView {
    /// Advance the planned branch if its held HEAD and current tip still match the plan.
    /// The caller holds the checkout for writing and protects the ref and object paths.
    pub fn advance_terminal_branch(
        &self,
        _held: &HeldCheckoutGit,
        _imported: &ImportedCheckpointObjects,
        update: &TerminalBranchUpdate<'_>,
        _protected: &dyn Fn(&Path) -> bool,
    ) -> Result<(), TerminalBranchError> {
        let _ = (update.reference, update.expected);
        Err(TerminalBranchError::Unavailable)
    }
}
