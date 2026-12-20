//! The system-automation group's native stale claim sweep, gated on the tasks family and bound
//! only on a hub.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::sweep::{RunSessionGuard, sweep_stale_claims};
use serde_json::Value;

use super::natives::NativeContext;
use super::registry::AttemptContext;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop};

/// The loop-list step this replaces.
pub const CLAIM_SWEEP_STEP: &str = "stale-claim-sweep";

/// The loop-list group the step runs in.
pub const CLAIM_SWEEP_GROUP: &str = "system-automation";

/// The checkpoint that moves the sweep with the tasks family.
pub const CLAIM_SWEEP_CUT: &str = "CP-TEMPLATE-CLOSE-CUT";

/// The group's on switch (src/gobby/worker/periodic/automation.py:76-79).
const ENABLED_KEY: &str = "system_loops.automation.enabled";

const APPLICATION_NAME: &str = "gobby-gdaemon-claim-sweep";
/// The pool's smallest native share.
const POOL_SIZE: usize = 2;
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// The database URL holds a password, so the type has no `Debug`.
struct ClaimSweepStep {
    database_url: String,
    fence: Option<WriteFence>,
}

impl ClaimSweepStep {
    /// The active setting, else its contract default. A value that is not a boolean, which
    /// activation never publishes, reads as off: the sweep releases claims, so it fails closed.
    fn enabled(epoch: Option<&ConfigEpoch>) -> bool {
        let active = epoch.and_then(|epoch| epoch.active_values.get(ENABLED_KEY));
        match active.or_else(|| exact_key_default(ENABLED_KEY)) {
            Some(Value::Bool(enabled)) => *enabled,
            Some(_) => {
                tracing::warn!(
                    target: "gobby.tasks",
                    "stale claim sweep skipped: {ENABLED_KEY} is not a boolean"
                );
                false
            }
            None => true,
        }
    }
}

impl NativeStep for ClaimSweepStep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    /// One sweep while `system_loops.automation.enabled` is on; a failed sweep reports not ok,
    /// so the group skips the rest of its tick as Python's raise does.
    fn run_attempt(&self, _stop: NativeStop, attempt: Option<&AttemptContext>) -> NativeFuture {
        let enabled = Self::enabled(attempt.map(|attempt| &attempt.epoch));
        let now = attempt.map_or_else(Utc::now, |attempt| attempt.utc_anchor.into());
        let database_url = self.database_url.clone();
        let fence = self.fence.clone();
        Box::pin(async move {
            if !enabled {
                return NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: None,
                };
            }
            match sweep(&database_url, fence, now).await {
                Ok(count) => NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: Some(count),
                },
                Err(error) => {
                    tracing::error!(target: "gobby.tasks", "stale claim sweep failed: {error}");
                    NativeOutcome {
                        ok: false,
                        error: Some(error),
                        next_delay: None,
                        count: None,
                    }
                }
            }
        })
    }
}

/// One sweep over its own fenced pool, as the rotation step does.
async fn sweep(
    database_url: &str,
    fence: Option<WriteFence>,
    now: DateTime<Utc>,
) -> Result<u64, String> {
    let pool = Pool::build(
        database_url,
        PoolSettings {
            max_size: POOL_SIZE,
            application_name: APPLICATION_NAME.to_owned(),
            acquire_timeout: ACQUIRE_TIMEOUT,
        },
    )
    .map_err(|error| error.to_string())?;
    let pool = match fence {
        Some(fence) => pool.with_fence(fence),
        None => pool,
    };
    sweep_stale_claims(&pool, now, RunSessionGuard::Off)
        .await
        .map(|outcome| outcome.released)
        .map_err(|error| error.to_string())
}

/// Builds the step from the lease's context.
pub fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(ClaimSweepStep {
        database_url: context.database_url.to_owned(),
        fence: context.fence.cloned(),
    }))
}

/// The tasks family's Native backend activates this cut.
pub fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CLAIM_SWEEP_CUT
}

#[cfg(test)]
#[path = "claim_sweep/tests.rs"]
mod tests;
