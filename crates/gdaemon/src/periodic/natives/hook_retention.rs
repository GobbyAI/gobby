//! Lease-owned replacements for the hooks family's receipt retention and the expiry group's
//! hook-effect retirement, startup-mark pruning and Codex thread-host pruning worker steps.
//!
//! These steps run the SQL already ported in `gobby_ingress::maintenance` through the admitted
//! serve pool under the lease fence, at the lease's clock.

use std::io;
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use gobby_core::periodic::{
    AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use gobby_ingress::maintenance::{
    HOOK_RECEIPT_PRUNE_MAX_ENTRIES, prune_hook_receipts, prune_startup_marks, prune_thread_hosts,
    retire_expired_session_hook_effects,
};

use crate::periodic::run_lease::RunLease;

pub(super) const RECEIPT_RETENTION: &str = "hook-receipt-retention";
pub(super) const RETIRE_HOOK_EFFECTS: &str = "retire-hook-effects";
pub(super) const PRUNE_STARTUP_MARKS: &str = "prune-startup-marks";
pub(super) const PRUNE_THREAD_HOSTS: &str = "prune-thread-hosts";
pub(super) const CUT: &str = "CP-WAVE4-CUT";

/// Accepts only [`CUT`]. It adds no second switch: the hooks family's Native mode is the
/// lease's own gate.
pub(super) fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CUT
}

#[derive(Clone, Copy)]
enum Kind {
    ReceiptRetention,
    RetireEffects,
    PruneStartupMarks,
    PruneThreadHosts,
}

pub(super) fn receipt_retention(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Kind::ReceiptRetention)
}

pub(super) fn retire_effects(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Kind::RetireEffects)
}

pub(super) fn startup_marks(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Kind::PruneStartupMarks)
}

pub(super) fn thread_hosts(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Kind::PruneThreadHosts)
}

fn build(context: &NativeContext<'_>, kind: Kind) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Hook maintenance requires a lease fence"))?;
    let pool = context
        .family
        .and_then(|family| family.serve_pool())
        .ok_or_else(|| io::Error::other("Hook maintenance requires the shared serve pool"))?;
    let lease = RunLease::new(pool, fence)
        .ok_or_else(|| io::Error::other("Hook maintenance pool does not match the lease fence"))?;
    Ok(Arc::new(HookMaintenance {
        kind,
        lease,
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

struct HookMaintenance {
    kind: Kind,
    lease: RunLease,
    clock: fn() -> SystemTime,
}

impl NativeStep for HookMaintenance {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    /// The pass's `now` is the attempt's anchor, or without one the lease's clock at entry.
    fn run_attempt(&self, _stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
        let now =
            DateTime::<Utc>::from(context.map_or_else(self.clock, |context| context.utc_anchor));
        let kind = self.kind;
        let lease = self.lease.clone();
        Box::pin(self.lease.clone().run(async move {
            let pool = lease.pool();
            let error = match kind {
                // Python lets a prune failure reach the group (worker/periodic/messaging.py:167).
                Kind::ReceiptRetention => {
                    match prune_hook_receipts(pool, now, HOOK_RECEIPT_PRUNE_MAX_ENTRIES).await {
                        Ok(result) => {
                            if result.deleted > 0 {
                                tracing::info!(
                                    target: "gobby.daemon",
                                    deleted = result.deleted,
                                    backlog_remaining = result.truncated,
                                    "Pruned {} expired hook receipt(s)",
                                    result.deleted
                                );
                            }
                            None
                        }
                        Err(error) => Some(format!("hook receipt prune failed: {error}")),
                    }
                }
                // Python logs and swallows a retirement failure (worker/periodic/sessions.py:131).
                Kind::RetireEffects => {
                    if let Err(error) = retire_expired_session_hook_effects(pool, now).await {
                        tracing::warn!(
                            target: "gobby.daemon",
                            error = %error,
                            "Failed to retire hook effects for expired sessions"
                        );
                    }
                    None
                }
                Kind::PruneStartupMarks => {
                    if prune_startup_marks(pool, now).await.is_err() {
                        tracing::warn!(
                            target: "gobby.daemon",
                            "Failed to prune unconsumed session startup marks"
                        );
                    }
                    None
                }
                Kind::PruneThreadHosts => {
                    if prune_thread_hosts(pool, now).await.is_err() {
                        tracing::warn!(
                            target: "gobby.daemon",
                            "Failed to prune stale Codex thread registrations"
                        );
                    }
                    None
                }
            };
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count: None,
            }
        }))
    }
}
