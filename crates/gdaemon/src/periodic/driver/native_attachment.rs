//! Native-only admission across the previous generation's retirement.

use std::collections::BTreeSet;
use std::sync::Arc;

use gobby_core::recovery_step::RecoverySlot;
use tokio::time::timeout_at;

use super::{Admitted, Generation, GenerationOwner, Lease};
use crate::lifecycle::no_worker::NoWorkerAuthority;

impl Lease {
    fn native_current(&self, proof: &NoWorkerAuthority) -> bool {
        self.running()
            && self
                .native_fence
                .as_ref()
                .is_some_and(|fence| proof.holds(fence))
    }

    pub(super) fn attach_native(
        &mut self,
        proof: Arc<NoWorkerAuthority>,
        succeeded: BTreeSet<RecoverySlot>,
    ) {
        if !self.native_current(&proof) {
            return;
        }
        let generation = proof.generation();
        self.replace_generation(generation);
        let registry = Arc::clone(&self.registry);
        let admitted = self.admitted.clone();
        let mut unsettled = self.unsettled.subscribe();
        let settle_by = self.settle_by;
        let ready = Arc::clone(&proof);
        let admission = tokio::spawn(async move {
            let _ = timeout_at(settle_by, unsettled.wait_for(BTreeSet::is_empty)).await;
            let withheld = registry.with_unsettled_owner_cohorts(unsettled.borrow().clone());
            let _ = admitted.send(Admitted::NoWorker(ready, withheld));
        });
        self.current = Some(Generation::new(
            generation,
            GenerationOwner::Native(proof),
            succeeded,
            admission,
        ));
    }

    pub(super) fn start_no_worker(
        &mut self,
        proof: &Arc<NoWorkerAuthority>,
        withheld: BTreeSet<usize>,
    ) {
        if !self.native_current(proof) {
            return;
        }
        let Some(current) = self.current.as_mut().filter(|current| {
            matches!(&current.owner, GenerationOwner::Native(source) if Arc::ptr_eq(source, proof))
        }) else {
            return;
        };
        for &index in &withheld {
            self.registry.update(index, Some(current.id), |status| {
                status.withheld = Some("withheld:previous_owner_unsettled".to_owned());
            });
        }
        current.withheld = withheld;
        let succeeded = current.succeeded.clone();
        self.start_natives(&succeeded, Some(proof));
        self.start_generation_natives(None);
        self.registry.warn_periodic_health(proof.generation());
    }
}
