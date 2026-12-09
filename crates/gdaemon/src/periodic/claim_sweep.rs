//! The system-automation group's native stale claim sweep, gated on the tasks family and bound
//! only on a hub.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::sweep::sweep_stale_claims;
use serde_json::Value;
use tokio::sync::watch;

use super::natives::NativeContext;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop};

/// The loop-list step this replaces.
pub const CLAIM_SWEEP_STEP: &str = "stale-claim-sweep";

/// The loop-list group the step runs in.
pub const CLAIM_SWEEP_GROUP: &str = "system-automation";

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
    config: Option<watch::Receiver<ConfigEpoch>>,
}

impl ClaimSweepStep {
    /// The active setting, else its contract default. A value that is not a boolean, which
    /// activation never publishes, reads as off: the sweep releases claims, so it fails closed.
    fn enabled(&self) -> bool {
        let active = self
            .config
            .as_ref()
            .and_then(|config| config.borrow().active_values.get(ENABLED_KEY).cloned());
        match active.as_ref().or_else(|| exact_key_default(ENABLED_KEY)) {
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
    /// One sweep while `system_loops.automation.enabled` is on; a failed sweep reports not ok,
    /// so the group skips the rest of its tick as Python's raise does.
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let enabled = self.enabled();
        let database_url = self.database_url.clone();
        let fence = self.fence.clone();
        Box::pin(async move {
            if !enabled {
                return NativeOutcome {
                    ok: true,
                    error: None,
                    count: None,
                };
            }
            match sweep(&database_url, fence).await {
                Ok(released) => NativeOutcome {
                    ok: true,
                    error: None,
                    count: Some(released),
                },
                Err(error) => {
                    tracing::error!(target: "gobby.tasks", "stale claim sweep failed: {error}");
                    NativeOutcome {
                        ok: false,
                        error: Some(error),
                        count: None,
                    }
                }
            }
        })
    }
}

/// One sweep over its own fenced pool, as the rotation step does.
async fn sweep(database_url: &str, fence: Option<WriteFence>) -> Result<u64, String> {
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
    sweep_stale_claims(&pool, Utc::now())
        .await
        .map_err(|error| error.to_string())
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
