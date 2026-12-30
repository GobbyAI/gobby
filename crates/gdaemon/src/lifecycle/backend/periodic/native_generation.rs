//! Attachment of workerless recovery to the lease's periodic driver.

use gobby_core::recovery_step::{Reached, RecoverySlot};
use tokio::sync::watch;

use super::{BackendSupervisor, lock};
use crate::lease::LeaseState;
use crate::lifecycle::no_worker::NoWorkerAuthority;
use crate::lifecycle::recovery::driver::NoWorkerRecoveryOutcome;
use crate::lifecycle::worker_handshake::RunnerMode;

pub(super) struct RecoveryAdmission<'a> {
    pub(super) generation: u64,
    pub(super) lease_epoch: Option<i64>,
    pub(super) succeeded: &'a [RecoverySlot],
    pub(super) retryable: bool,
}

impl BackendSupervisor {
    pub(in crate::lifecycle::backend) fn attach_no_worker_outcome(
        &self,
        outcome: &NoWorkerRecoveryOutcome,
    ) {
        let (Some(recovery), Some(loss)) = (self.recovery_driver(), self.loss.as_ref()) else {
            return;
        };
        self.try_attach_native_recovery(
            RecoveryAdmission {
                generation: outcome.generation(),
                lease_epoch: outcome.lease_epoch(),
                succeeded: outcome.succeeded(),
                retryable: outcome.retryable() && !outcome.retrying_dream_only(),
            },
            recovery.progress_watch(),
            loss.watch(),
        );
    }

    pub(super) fn try_attach_native_recovery(
        &self,
        round: RecoveryAdmission<'_>,
        progress: watch::Receiver<Reached>,
        lease: watch::Receiver<LeaseState>,
    ) -> bool {
        if self.spawns || self.mode != RunnerMode::Rust || round.retryable {
            return false;
        }
        let Some(fence) = self.fence.as_ref() else {
            return false;
        };
        if Some(fence.epoch()) != round.lease_epoch {
            tracing::warn!(
                target: "gobby.lifecycle",
                generation = round.generation,
                reason = "fence epoch does not match",
                "no-worker native recovery attachment refused"
            );
            return false;
        }
        let Some(proof) = NoWorkerAuthority::issue(
            round.generation,
            fence.clone(),
            lease,
            progress,
            self.stop.started(),
        ) else {
            return false;
        };
        let driver = lock(&self.lease_work.driver);
        if let Some(driver) = driver.as_ref() {
            return driver.attach_native(proof, round.succeeded.iter().copied().collect());
        }
        drop(driver);
        tracing::warn!(
            target: "gobby.lifecycle",
            generation = round.generation,
            reason = "periodic driver missing",
            "no-worker native recovery attachment refused"
        );
        false
    }
}
