//! The system-automation group's native stale claim sweep, gated on the tasks family and bound
//! only on a hub.

use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::sweep::{
    HeldClaimWarnings, RunSessionGuard, SweepOutcome, sweep_stale_claims,
};
use serde_json::Value;

use super::agent_monitor;
use super::natives::{NATIVE_STEPS, NativeContext, NativeEntry};
use super::registry::AttemptContext;
use super::run_recovery::RUN_RECOVERY_STEP;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop};

/// The loop-list step this replaces.
pub const CLAIM_SWEEP_STEP: &str = "stale-claim-sweep";

/// The loop-list group the step runs in.
pub const CLAIM_SWEEP_GROUP: &str = "system-automation";

/// The checkpoint that moves the sweep with the tasks family.
pub const CLAIM_SWEEP_CUT: &str = "CP-TEMPLATE-CLOSE-CUT";

/// The cut of run recovery, which releases an agent run's claims once the agent is proven
/// gone. The sweep's run-session guard follows this cut, never whether recovery bound.
pub const RUN_RECOVERY_CUT: &str = "CP-WAVE2-CUT";

/// The family whose Native backend runs run recovery.
pub const RUN_RECOVERY_FAMILY: &str = "agents";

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
    /// Whether the sweep leaves an agent run's claims to run recovery, fixed when the lease
    /// builds the step.
    guard: RunSessionGuard,
    /// The held claims already warned about, so each is warned once across sweeps.
    warnings: Arc<Mutex<HeldClaimWarnings>>,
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
        let guard = self.guard;
        let warnings = Arc::clone(&self.warnings);
        Box::pin(async move {
            if !enabled {
                return NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: None,
                };
            }
            match sweep(&database_url, fence, now, guard).await {
                Ok(outcome) => {
                    warnings
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .warn(&outcome.held);
                    NativeOutcome {
                        ok: true,
                        error: None,
                        next_delay: None,
                        count: Some(outcome.released),
                    }
                }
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
    guard: RunSessionGuard,
) -> Result<SweepOutcome, String> {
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
    sweep_stale_claims(&pool, now, guard)
        .await
        .map_err(|error| error.to_string())
}

/// Builds the step from the lease's context, with its guard following run recovery's
/// registered cut.
pub fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(build(
        context,
        recovery_cut_active(context, NATIVE_STEPS),
    )))
}

/// Whether run recovery's cut is active: the predicate of the agent-monitor group's
/// `terminal-run-sessions` entry in `entries`, asked for [`RUN_RECOVERY_CUT`]. No entry, or one
/// without that cut, is inactive. It follows the cut, never whether recovery bound.
pub fn recovery_cut_active(context: &NativeContext<'_>, entries: &[NativeEntry]) -> bool {
    entries
        .iter()
        .find(|entry| entry.group == agent_monitor::GROUP && entry.step == RUN_RECOVERY_STEP)
        .and_then(|entry| entry.cut)
        .is_some_and(|cut| cut.id == RUN_RECOVERY_CUT && (cut.active)(RUN_RECOVERY_CUT, context))
}

/// The step built from `context`, with its run-session guard computed once from whether run
/// recovery's cut is active and from the lease's family set. With the cut active the guard is
/// On unless the set shows the agents family does not run Native; a context without a set
/// fails closed to On.
fn build(context: &NativeContext<'_>, recovery_cut_active: bool) -> ClaimSweepStep {
    let agents_run_native = context
        .native_families
        .is_none_or(|families| families.contains(RUN_RECOVERY_FAMILY));
    let guard = if recovery_cut_active && agents_run_native {
        RunSessionGuard::On
    } else {
        RunSessionGuard::Off
    };
    ClaimSweepStep {
        database_url: context.database_url.to_owned(),
        fence: context.fence.cloned(),
        guard,
        warnings: Arc::default(),
    }
}

/// The tasks family's Native backend activates this cut.
pub fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CLAIM_SWEEP_CUT
}

#[cfg(test)]
#[path = "claim_sweep/tests.rs"]
mod tests;
