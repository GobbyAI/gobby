//! Who finishes the worktree deletes an earlier daemon left behind: the
//! `worktree_delete_recovery` slot, filled by Python's op or by the native step.
//!
//! The native delete refuses a deleting row without its removal receipt, and only the native
//! delete writes one. So the native step takes the slot with the native `delete_worktree`
//! tool and the native checkout routes together; until then Python finishes its own rows.

use std::sync::Arc;

use gobby_agents::recovery::WorktreeDeleteRecovery;
use gobby_core::family::FamilyContext;
use gobby_core::recovery_step::{RecoveryRefused, RecoveryRegistry, RecoverySlot, StepTiming};

pub(crate) const FAMILY: &str = "checkouts";

/// Whether this serve selected the native `delete_worktree` tool. The owner row adds the
/// native route backend.
pub(crate) fn cut_active(_ctx: &FamilyContext) -> bool {
    false
}

/// Registers the slot's native step. It runs only while the owner row's cut is active.
pub(crate) fn register(registry: &RecoveryRegistry) -> Result<(), RecoveryRefused> {
    registry.register(
        FAMILY,
        RecoverySlot::WorktreeDeleteRecovery,
        StepTiming::OncePerProcess,
        Arc::new(WorktreeDeleteRecovery::default()),
    )
}

#[cfg(test)]
#[path = "checkout_recovery/tests.rs"]
mod tests;
