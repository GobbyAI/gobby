//! Durable preparation for terminal checkpoint publication.

use std::path::Path;

use uuid::Uuid;

use super::{
    CheckpointCommit, CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects,
    TerminalIndexError, TerminalIndexOriginal,
};

/// The admitted run, checkout and ref transition that own a pending record.
pub struct TerminalRecoveryPlan<'a> {
    pub run_id: Uuid,
    pub worktree_id: Uuid,
    pub reference: &'a str,
    pub original: &'a CheckpointCommit,
    pub checkpoint: &'a CheckpointCommit,
}

/// An opaque handle for a durable terminal publication preparation.
pub struct TerminalRecoveryPreparation {
    _pending: (),
}

impl CheckpointView {
    pub async fn prepare_terminal_recovery(
        &self,
        _held: &HeldCheckoutGit,
        _original: &TerminalIndexOriginal,
        _imported: &ImportedCheckpointObjects,
        _plan: &TerminalRecoveryPlan<'_>,
        _protected: &dyn Fn(&Path) -> bool,
    ) -> Result<TerminalRecoveryPreparation, TerminalIndexError> {
        Err(TerminalIndexError::Unavailable)
    }
}

impl HeldCheckoutGit {
    pub fn reopen_terminal_recovery(
        &self,
        _plan: &TerminalRecoveryPlan<'_>,
        _protected: &dyn Fn(&Path) -> bool,
    ) -> Result<TerminalRecoveryPreparation, TerminalIndexError> {
        Err(TerminalIndexError::Unavailable)
    }
}
