//! Who finishes the worktree deletes an earlier daemon left behind: the
//! `worktree_delete_recovery` slot, filled by Python's op or by the native step.
//!
//! The native delete refuses a deleting row without its removal receipt, and only the native
//! delete writes one. So the native step takes the slot with the native `delete_worktree`
//! tool and the native checkout routes together; until then Python finishes its own rows.

use std::sync::Arc;

use gobby_agents::recovery::{WorktreeDeleteRecovery, WorktreeRecoverySlot};
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::recovery_step::{RecoveryRefused, RecoveryRegistry, RecoverySlot, StepTiming};

use crate::mcp::intercept::NativeTools;
use crate::mcp::routing::Backend;

pub(crate) const FAMILY: &str = "checkouts";

/// Whether this serve selected the native `delete_worktree` tool. The owner row adds the
/// native route backend.
pub(crate) fn cut_active(ctx: &FamilyContext) -> bool {
    ctx.extension::<NativeTools>().is_some_and(|tools| {
        tools.table().backend("gobby-worktrees", "delete_worktree") == Backend::Native
    })
}

/// Fills the slot and tells the checkouts family that the slot owns the deleting worktrees.
pub(crate) fn install(
    extensions: &mut Extensions,
    registry: &RecoveryRegistry,
) -> Result<(), RecoveryRefused> {
    register(registry)?;
    extensions.insert(WorktreeRecoverySlot);
    Ok(())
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
