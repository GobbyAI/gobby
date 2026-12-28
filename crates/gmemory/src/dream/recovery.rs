//! The startup step that interrupts the dream runs a dead daemon left active.
//!
//! A run lives in the daemon process and survives a same-lease worker respawn. A new lease
//! runs this step before admitting dreams and drains any jobs left by the previous lease.

use std::sync::{Arc, OnceLock, Weak};

use gobby_core::{
    family::{FamilyContext, lifecycle::HookError},
    recovery_step::{NativeRecoveryStep, RecoverySlot, StepInput, StepOutput},
    route_family::BoxFut,
};

use super::{DreamStore, service::DreamService};

/// The recovery slot this reconcile serves.
pub(crate) const SLOT: RecoverySlot = RecoverySlot::MemoryDreamReconcile;

// A bound service can hold the family context that owns this recovery step.
pub(crate) struct Reconcile(pub(crate) Weak<OnceLock<Arc<dyn DreamService>>>);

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
            if ctx.config_epoch().revision <= 0 {
                return Err(HookError::Ordinary {
                    message: "memory dream configuration is unavailable".to_owned(),
                });
            }
            let pool = ctx.serve_pool().ok_or_else(failed)?;
            let store = DreamStore::new(pool);
            let binding = self.0.upgrade();
            if let Some(dream) = binding.as_deref().and_then(OnceLock::get) {
                dream.recover(store).await.map_err(|_| failed())?;
            } else {
                store
                    .reconcile_orphaned_runs()
                    .await
                    .map_err(|_| failed())?;
            }
            Ok(StepOutput::Done)
        })
    }
}
