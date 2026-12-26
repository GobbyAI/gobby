//! Generation authority issued by the no-worker supervisor under its held lease.

use std::collections::BTreeSet;

use gobby_core::recovery_step::{Reached, RecoverySlot};
use gobby_core::write_fence::WriteFence;
use tokio::sync::watch;

use crate::lease::LeaseState;
use crate::periodic::{GroupSpec, Registry, SegmentSpec};

/// Evidence that this generation can run without a Python owner. Native bindings, receipts
/// and recovery prerequisites still need to be checked independently.
pub(crate) struct NoWorkerAuthority {
    generation: u64,
    fence: WriteFence,
    lease: watch::Receiver<LeaseState>,
    progress: watch::Receiver<Reached>,
    stopping: watch::Receiver<bool>,
}

/// Every periodic member of a mapped cohort needs a bound native and any applicable row
/// receipt. A successful recovery slot cannot stand in for either of those.
pub(crate) fn mapped_receipts(
    registry: &Registry,
    spec: &GroupSpec,
    succeeded: &BTreeSet<RecoverySlot>,
    generation: u64,
    eligible: impl Fn(&GroupSpec) -> bool,
) -> bool {
    let Some(owners) = registry.owners() else {
        return false;
    };
    let specs = registry.groups();
    let periodic_ready = |step: &str| {
        specs.iter().any(|member| {
            let legacy = crate::cron_runtime::legacy_periodic_step(&member.group);
            member.segments.iter().any(|segment| {
                matches!(segment, SegmentSpec::Native { step: bound, .. }
                    if (bound == step || legacy == Some(step)) && registry.native(bound).is_some())
            }) && eligible(member)
                && registry
                    .ready(&member.group)
                    .is_none_or(|ready| ready(generation))
        })
    };
    registry
        .mapped_steps(spec)
        .into_iter()
        .all(|step| owners.no_worker_cohort_proven(step, succeeded, &periodic_ready))
}

impl NoWorkerAuthority {
    pub(super) fn issue(
        generation: u64,
        fence: WriteFence,
        lease: watch::Receiver<LeaseState>,
        progress: watch::Receiver<Reached>,
        stopping: watch::Receiver<bool>,
    ) -> Option<Self> {
        let proof = Self {
            generation,
            fence,
            lease,
            progress,
            stopping,
        };
        proof.is_current().then_some(proof)
    }

    #[cfg(test)]
    pub(crate) fn issue_for_periodic_test(
        generation: u64,
        lease: watch::Receiver<LeaseState>,
        progress: watch::Receiver<Reached>,
        stopping: watch::Receiver<bool>,
    ) -> Self {
        Self::issue(
            generation,
            WriteFence::new("periodic-schedule-fixture", 1),
            lease,
            progress,
            stopping,
        )
        .expect("a current periodic test authority")
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn holds(&self, fence: &WriteFence) -> bool {
        self.fence == *fence && self.is_current()
    }

    pub(crate) fn is_current(&self) -> bool {
        // Leave the lease watch's version unseen after issue. A loss keeps this proof
        // revoked even if the publisher subsequently acquires another lease.
        self.generation != 0
            && *self.lease.borrow() == LeaseState::Active
            && matches!(self.lease.has_changed(), Ok(false))
            && self.stopping.has_changed().is_ok()
            && !*self.stopping.borrow()
            && self.progress.has_changed().is_ok()
            && {
                let reached = self.progress.borrow();
                reached.complete && reached.spawn == self.generation
            }
    }
}
