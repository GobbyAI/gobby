//! Lease-bound steps for the hourly isolation maintenance row.

use std::{io, sync::Arc};

use gobby_agents::hourly_isolation::{self, Step};
use gobby_core::config::landing_worktree_limits::CheckoutExpiryOwner;
use gobby_core::family::FamilyContext;

use super::{Construct, NativeContext, NativeEntry, agent_cleanup};
use crate::periodic::registry::{NativeFuture, NativeOutcome, NativeStep, NativeStop};
use crate::periodic::run_lease::RunLease;

pub(super) const EXPIRED_WORKTREES: &str = "expired-worktrees";
pub(super) const EXPIRED_CLONES: &str = "expired-clones";
pub(super) const REMOTE_EXPIRY: &str = "remote-workspace-expiry";
pub(super) const MISSING_RECORDS: &str = "missing-isolation-records";
pub(super) const RECONCILE: &str = "isolation-registry-reconcile";

pub(super) const fn entry(step: &'static str, construct: Construct) -> NativeEntry {
    // Python owns expiry until checkout admission also covers the Git mutation.
    NativeEntry::existing(
        "expired-isolation-cleanup",
        step,
        Some("agents"),
        false,
        construct,
    )
    .atomic_row()
    .cut(agent_cleanup::CUT, cut_active)
}

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    CheckoutExpiryOwner::current() == CheckoutExpiryOwner::Native
}

pub(super) fn worktrees(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Step::ExpiredWorktrees)
}

pub(super) fn clones(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Step::ExpiredClones)
}

pub(super) fn remote(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Step::RemoteExpiry)
}

pub(super) fn missing(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Step::MissingRecords)
}

pub(super) fn reconcile(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Step::Reconcile)
}

fn build(context: &NativeContext<'_>, step: Step) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Isolation maintenance requires the agents context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| io::Error::other("Isolation maintenance requires the shared serve pool"))?;
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Isolation maintenance requires a lease fence"))?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| {
        io::Error::other("Isolation maintenance pool does not match the lease fence")
    })?;
    Ok(Arc::new(IsolationMaintenance {
        family: family.clone(),
        lease,
        step,
    }))
}

struct IsolationMaintenance {
    family: FamilyContext,
    lease: RunLease,
    step: Step,
}

impl NativeStep for IsolationMaintenance {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let family = self.family.clone();
        let step = self.step;
        Box::pin(self.lease.clone().run(async move {
            let result = hourly_isolation::run(&family, step, || *stop.0.borrow()).await;
            let (count, error) = match result {
                Ok(count) => (Some(count), None),
                Err(_) => (None, Some("isolation_maintenance_failed".into())),
            };
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count,
            }
        }))
    }
}
