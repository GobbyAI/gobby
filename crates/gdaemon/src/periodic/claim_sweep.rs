//! The system-automation group's native stale claim sweep, gated on the tasks family and bound
//! only on a hub.

use std::io;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::write_fence::WriteFence;
use tokio::sync::watch;

use super::natives::NativeContext;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop};

/// The loop-list step this replaces.
pub const CLAIM_SWEEP_STEP: &str = "stale-claim-sweep";

/// The loop-list group the step runs in.
pub const CLAIM_SWEEP_GROUP: &str = "system-automation";

/// The database URL holds a password, so the type has no `Debug`.
struct ClaimSweepStep {
    database_url: String,
    fence: Option<WriteFence>,
    config: Option<watch::Receiver<ConfigEpoch>>,
}

impl NativeStep for ClaimSweepStep {
    /// One sweep while `system_loops.automation.enabled` is on; a failed sweep reports not ok,
    /// so the group skips the rest of its tick as Python's raise does.
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let _ = (&self.database_url, &self.fence, &self.config);
        Box::pin(async {
            NativeOutcome {
                ok: false,
                error: Some("native stale claim sweep is not implemented".to_owned()),
                count: None,
            }
        })
    }
}

/// Builds the step from the lease's context.
pub fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(ClaimSweepStep {
        database_url: context.database_url.to_owned(),
        fence: context.fence.cloned(),
        config: context.config.cloned(),
    }))
}

#[cfg(test)]
#[path = "claim_sweep/tests.rs"]
mod tests;
