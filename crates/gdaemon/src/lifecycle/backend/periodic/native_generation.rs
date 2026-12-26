use gobby_core::recovery_step::{Reached, RecoverySlot};
use tokio::sync::watch;

use super::BackendSupervisor;
use crate::lease::LeaseState;

pub(super) struct RecoveryAdmission<'a> {
    pub(super) generation: u64,
    pub(super) lease_epoch: Option<i64>,
    pub(super) succeeded: &'a [RecoverySlot],
    pub(super) retryable: bool,
}

impl BackendSupervisor {
    pub(super) fn try_attach_native_recovery(
        &self,
        round: RecoveryAdmission<'_>,
        _progress: watch::Receiver<Reached>,
        _lease: watch::Receiver<LeaseState>,
    ) -> bool {
        let _ = (
            round.generation,
            round.lease_epoch,
            round.succeeded,
            round.retryable,
        );
        false
    }
}
