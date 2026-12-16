//! Lease-owned replacement for the Skills retention worker step.

use std::io;
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::periodic::{
    AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_skills::registry::purge_soft_deleted_before;

pub(super) const STEP: &str = "skill-retention-purge";
pub(super) const CUT: &str = "CP-WAVE1-CUT";
const RETENTION_DAYS: &str = "skills.soft_delete_retention_days";
const DEFAULT_DAYS: i64 = 30;

pub(super) fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CUT
}

pub(super) fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Skills retention requires a lease fence"))?;
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Skills retention requires a family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| io::Error::other("Skills retention requires the shared serve pool"))?;
    let capture = pool.capture_fence_for(fence).ok_or_else(|| {
        io::Error::other("Skills retention requires the matching serve pool fence")
    })?;
    Ok(Arc::new(Retention {
        family: family.clone(),
        pool,
        capture,
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

struct Retention {
    family: FamilyContext,
    pool: Arc<Pool>,
    capture: FenceCapture,
    clock: fn() -> SystemTime,
}

fn cutoff(epoch: &ConfigEpoch, anchor: SystemTime) -> Result<SystemTime, DomainError> {
    let invalid = || {
        DomainError::new(
            DomainErrorClass::Validation,
            "Skills retention days must be a positive number of days within timestamp range",
        )
    };
    let days = match epoch.active_values.get(RETENTION_DAYS) {
        Some(value) => value
            .as_i64()
            .filter(|days| *days > 0)
            .ok_or_else(invalid)?,
        None => DEFAULT_DAYS,
    };
    TimeDelta::try_days(days)
        .and_then(|duration| DateTime::<Utc>::from(anchor).checked_sub_signed(duration))
        .map(SystemTime::from)
        .ok_or_else(invalid)
}

impl NativeStep for Retention {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
        let (epoch, anchor) = context.map_or_else(
            || (self.family.config_epoch(), (self.clock)()),
            |context| (context.epoch.clone(), context.utc_anchor),
        );
        let pool = Arc::clone(&self.pool);
        let capture = self.capture.clone();
        Box::pin(async move {
            let result = match cutoff(&epoch, anchor) {
                Ok(before) if !*stop.0.borrow() => {
                    capture
                        .scope(purge_soft_deleted_before(&pool, before))
                        .await
                }
                Ok(_) => Ok(0),
                Err(error) => Err(error),
            };
            let error = match result {
                Ok(removed) => {
                    if removed > 0 {
                        tracing::info!(target: "gobby.skills", removed, "Skill retention purge removed soft-deleted skills");
                    }
                    None
                }
                Err(error) => Some(error.message().to_owned()),
            };
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count: None,
            }
        })
    }
}
