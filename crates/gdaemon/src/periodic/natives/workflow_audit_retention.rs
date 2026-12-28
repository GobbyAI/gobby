//! Hub-owned workflow audit retention, using the lease's captured config and clock.

use std::{io, sync::Arc, time::SystemTime};

use chrono::{DateTime, Utc};
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::periodic::{
    AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use gobby_core::postgres_pool::TransactionError;
use gobby_ingress::maintenance::prune_workflow_audit;

use crate::periodic::run_lease::RunLease;

pub(super) const GROUP: &str = "workflow-audit-cleanup";
pub(super) const STEP: &str = "workflow-audit-retention";
const RETENTION_DAYS: &str = "session_lifecycle.workflow_audit_retention_days";
const DEFAULT_DAYS: u32 = 7;

pub(super) fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Workflow audit retention requires a lease fence"))?;
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Workflow audit retention requires a family context"))?;
    let pool = family.serve_pool().ok_or_else(|| {
        io::Error::other("Workflow audit retention requires the shared serve pool")
    })?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| {
        io::Error::other("Workflow audit retention requires the matching serve pool fence")
    })?;
    Ok(Arc::new(Retention {
        family: family.clone(),
        lease,
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

fn retention_days(epoch: &ConfigEpoch) -> Option<u32> {
    match epoch.active_values.get(RETENTION_DAYS) {
        None => Some(DEFAULT_DAYS),
        Some(value) => {
            let days = value.as_u64().filter(|days| *days > 0)?;
            u32::try_from(days).ok()
        }
    }
}

struct Retention {
    family: FamilyContext,
    lease: RunLease,
    clock: fn() -> SystemTime,
}

impl NativeStep for Retention {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
        let (days, anchor) = context.map_or_else(
            || (retention_days(&self.family.config_epoch()), (self.clock)()),
            |context| (retention_days(&context.epoch), context.utc_anchor),
        );
        let lease = self.lease.clone();
        Box::pin(self.lease.clone().run(async move {
            let mut error = None;
            if let Some(days) = days
                && !*stop.0.borrow()
            {
                let result =
                    prune_workflow_audit(lease.pool(), DateTime::<Utc>::from(anchor), days).await;
                match result {
                    Ok(removed) if removed > 0 => {
                        tracing::info!(
                            target: "gobby.workflows",
                            removed,
                            "Periodic workflow-audit cleanup removed old entries"
                        );
                    }
                    Ok(_) => {}
                    Err(cause) => {
                        if let Some(TransactionError::Stale(stale)) =
                            cause.downcast_ref::<TransactionError>()
                        {
                            error = Some(stale.to_string());
                        } else {
                            tracing::warn!(
                                target: "gobby.workflows",
                                "Failed to clean up workflow audit entries"
                            );
                        }
                    }
                }
            }
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count: None,
            }
        }))
    }
}
