//! The startup step that interrupts the dream runs a dead daemon left active.
//!
//! A run lives in the daemon process, so it survives a worker respawn: the step runs once per
//! process, and only before that process admits a run.

use gobby_core::{
    family::{FamilyContext, lifecycle::HookError},
    recovery_step::{NativeRecoveryStep, RecoverySlot, StepInput, StepOutput},
    route_family::BoxFut,
};

use super::DreamStore;

/// The recovery slot this reconcile serves.
pub(crate) const SLOT: RecoverySlot = RecoverySlot::MemoryDreamReconcile;

pub(crate) struct Reconcile;

impl NativeRecoveryStep for Reconcile {
    fn run<'a>(
        &'a self,
        ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            // The failure names no cause: a store error can carry stored text.
            let failed = || HookError::Ordinary {
                message: "memory dream reconcile failed".to_owned(),
            };
            let pool = ctx.serve_pool().ok_or_else(failed)?;
            DreamStore::new(pool)
                .reconcile_orphaned_runs()
                .await
                .map_err(|_| failed())?;
            Ok(StepOutput::Done)
        })
    }
}
