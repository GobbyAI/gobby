use std::{io, sync::Arc, time::SystemTime};

use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::periodic::{
    AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::write_fence::WriteFence;
use gobby_memory::dream::{DreamApplyError, DreamHiddenAction, DreamStore, DreamStoreError};

pub(crate) const FAMILY: &str = "memory";
pub(super) const GROUP: &str = "session-expire";
pub(crate) const PURGE: &str = "dream-hidden-purge";
pub(crate) const PRUNE: &str = "dream-run-history-prune";
pub(super) const CUT: &str = "CP-WAVE3-CUT";
pub(super) const COHORT: &[(&str, &str)] = &[(GROUP, PURGE), (GROUP, PRUNE)];

pub(super) fn cut_active(id: &str, context: &NativeContext<'_>) -> bool {
    id == CUT && context.family.is_some_and(owner_cut_active)
}

pub(crate) fn owner_cut_active(context: &FamilyContext) -> bool {
    context.serve_pool().is_some()
}

pub(super) fn purge(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Job::Purge)
}

pub(super) fn prune(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Job::Prune)
}

fn step(context: &NativeContext<'_>, job: Job) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Dream retention requires a family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| io::Error::other("Dream retention requires the shared serve pool"))?;
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Dream retention requires a lease fence"))?;
    let capture = pool.capture_fence_for(fence).ok_or_else(|| {
        io::Error::other("Dream retention requires the matching serve pool fence")
    })?;
    Ok(Arc::new(Retention {
        job,
        family: family.clone(),
        pool,
        fence: fence.clone(),
        capture,
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

#[derive(Clone, Copy)]
enum Job {
    Purge,
    Prune,
}

struct Retention {
    job: Job,
    family: FamilyContext,
    pool: Arc<Pool>,
    fence: WriteFence,
    capture: FenceCapture,
    clock: fn() -> SystemTime,
}

impl NativeStep for Retention {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, attempt: Option<&AttemptContext>) -> NativeFuture {
        let (epoch, anchor) = attempt.map_or_else(
            || (self.family.config_epoch(), (self.clock)()),
            |attempt| (attempt.epoch.clone(), attempt.utc_anchor),
        );
        let job = self.job;
        let family = self.family.clone();
        let pool = Arc::clone(&self.pool);
        let fence = self.fence.clone();
        let capture = self.capture.clone();
        Box::pin(async move {
            let result = if *stop.0.borrow() {
                Ok(0)
            } else if pool.capture_fence_for(&fence).is_none() {
                Err(())
            } else {
                let store = DreamStore::new(pool);
                capture
                    .scope(async move {
                        match job {
                            Job::Purge => purge_hidden(&store, family, epoch, anchor, stop).await,
                            Job::Prune => prune_history(&store, &epoch, anchor).await,
                        }
                    })
                    .await
            };
            NativeOutcome {
                ok: result.is_ok(),
                error: result
                    .is_err()
                    .then(|| "Dream retention write authority changed".to_owned()),
                next_delay: None,
                count: result.ok(),
            }
        })
    }
}

async fn purge_hidden(
    store: &DreamStore,
    family: FamilyContext,
    epoch: ConfigEpoch,
    anchor: SystemTime,
    stop: NativeStop,
) -> Result<u64, ()> {
    let mut count = 0;
    for (action, key, default) in [
        (
            DreamHiddenAction::Delete,
            "memory.dream.purge_delete_after_days",
            30,
        ),
        (
            DreamHiddenAction::Review,
            "memory.dream.purge_review_after_days",
            90,
        ),
    ] {
        if *stop.0.borrow() {
            break;
        }
        let Some(days) = retention_days(&epoch, key, default) else {
            tracing::warn!(?action, "Invalid dream purge window");
            continue;
        };
        match store
            .purge_dream_hidden_with_projections(
                action,
                days,
                anchor,
                family.clone(),
                epoch.clone(),
            )
            .await
        {
            Ok(removed) => {
                count += removed;
                if removed > 0 {
                    tracing::info!(?action, removed, "Purged dream-hidden memories");
                }
            }
            Err(DreamApplyError::Transaction(
                TransactionError::Stale(_) | TransactionError::Unfenced,
            )) => return Err(()),
            Err(_) => tracing::warn!(?action, "Dream hidden purge transaction failed"),
        }
    }
    Ok(count)
}

async fn prune_history(
    store: &DreamStore,
    epoch: &ConfigEpoch,
    anchor: SystemTime,
) -> Result<u64, ()> {
    let Some(days) = retention_days(epoch, "memory.dream.run_retention_days", 30) else {
        tracing::warn!("Invalid dream run history retention window");
        return Ok(0);
    };
    match store.prune_runs_at(days, anchor).await {
        Ok(removed) => {
            if removed > 0 {
                tracing::info!(removed, "Pruned dream run history");
            }
            Ok(removed)
        }
        Err(DreamStoreError::Transaction(
            TransactionError::Stale(_) | TransactionError::Unfenced,
        )) => Err(()),
        Err(_) => {
            tracing::warn!("Dream run history prune transaction failed");
            Ok(0)
        }
    }
}

fn retention_days(epoch: &ConfigEpoch, key: &str, default: i32) -> Option<i32> {
    match epoch.active_values.get(key) {
        None => Some(default),
        Some(value) => value
            .as_i64()
            .and_then(|days| i32::try_from(days).ok())
            .filter(|days| *days > 0),
    }
}
