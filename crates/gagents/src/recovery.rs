//! Start-time reconciliation of worktree rows left in the deleting state.

use gobby_core::family::FamilyContext;

/// Counts for one recovery pass, including refusals that retain deleting rows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    pub attempted: usize,
    pub completed: usize,
    pub refused: usize,
    pub failed: usize,
}

/// Scans deleting rows. The signature is available for tests before the native pass lands.
pub async fn recover_deleting(_context: &FamilyContext) -> RecoveryReport {
    RecoveryReport::default()
}
