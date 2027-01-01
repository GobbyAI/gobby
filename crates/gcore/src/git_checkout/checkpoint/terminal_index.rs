//! Conditional installation and restoration of a terminal checkpoint index.

use std::path::Path;

use super::{CheckpointCommit, CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects};

/// The authoritative index observed before the private view is staged.
pub struct TerminalIndexOriginal {
    _pending: (),
}

/// The installed index and its corresponding recovery evidence.
#[derive(Debug)]
pub struct TerminalIndexReceipt {
    _pending: (),
}

#[derive(Debug, thiserror::Error)]
pub enum TerminalIndexError {
    #[error("terminal index reconciliation is unavailable")]
    Unavailable,
    #[error("terminal index changed since the expected observation")]
    Conflict,
    #[error("terminal index installation could not be confirmed")]
    InstallUncertain(Box<TerminalIndexReceipt>),
    #[error("terminal index restoration could not be confirmed")]
    RestoreUncertain,
}

impl CheckpointView {
    pub fn capture_terminal_index(
        &self,
        _held: &HeldCheckoutGit,
        _original_tip: &CheckpointCommit,
        _protected: &dyn Fn(&Path) -> bool,
    ) -> Result<TerminalIndexOriginal, TerminalIndexError> {
        Ok(TerminalIndexOriginal { _pending: () })
    }

    pub async fn install_terminal_index(
        &mut self,
        _held: &HeldCheckoutGit,
        _original: TerminalIndexOriginal,
        _imported: &ImportedCheckpointObjects,
        _protected: &dyn Fn(&Path) -> bool,
    ) -> Result<TerminalIndexReceipt, TerminalIndexError> {
        Err(TerminalIndexError::Unavailable)
    }

    pub fn restore_terminal_index(
        &self,
        _held: &HeldCheckoutGit,
        _installed: &TerminalIndexReceipt,
        _protected: &dyn Fn(&Path) -> bool,
    ) -> Result<(), TerminalIndexError> {
        Err(TerminalIndexError::Unavailable)
    }
}
