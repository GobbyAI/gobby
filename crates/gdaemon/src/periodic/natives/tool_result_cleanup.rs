//! The stored-result expiry pass for the MCP cutover.

use std::io;
use std::sync::Arc;

use gobby_core::family::FamilyContext;
use gobby_core::periodic::{
    AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use gobby_core::tool_results::{config, store};

use super::NativeEntry;
use crate::periodic::run_lease::RunLease;

const STEP: &str = "tool-result-cleanup";

pub(super) const ENTRY: NativeEntry =
    NativeEntry::existing(STEP, STEP, None, true, construct).cut("CP-WAVE5-CUT", cut_active);

// The activation that flips result retrieval also transfers this existing worker slot.
fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

fn construct(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("tool-result cleanup requires the family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| io::Error::other("tool-result cleanup requires the shared serve pool"))?;
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("tool-result cleanup requires a lease fence"))?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| {
        io::Error::other("tool-result cleanup pool does not match the lease fence")
    })?;
    Ok(Arc::new(Cleanup {
        lease,
        family: family.clone(),
    }))
}

struct Cleanup {
    lease: RunLease,
    family: FamilyContext,
}

impl NativeStep for Cleanup {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, _stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
        let epoch = context.map_or_else(|| self.family.config_epoch(), |ctx| ctx.epoch.clone());
        let lease = self.lease.clone();
        Box::pin(self.lease.clone().run(async move {
            let values = epoch
                .active_values
                .iter()
                .filter(|(key, _)| key.starts_with(config::KEY_PREFIX))
                .map(|(key, value)| (key.clone(), value.to_string()))
                .collect();
            let mut source = config::MapConfigSource::new(values);
            let Ok(cfg) = config::resolve(&mut source) else {
                return failed("tool-result cleanup configuration unavailable");
            };
            let Ok(count) = store::cleanup_expired(lease.pool(), cfg.retention_days as i32).await
            else {
                return failed("tool-result cleanup failed");
            };
            if count > 0 {
                tracing::info!(count, "removed expired stored tool results");
            }
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: Some(count),
            }
        }))
    }
}

fn failed(message: &str) -> NativeOutcome {
    NativeOutcome {
        ok: false,
        error: Some(message.into()),
        next_delay: None,
        count: None,
    }
}
