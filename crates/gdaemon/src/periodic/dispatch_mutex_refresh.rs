//! The agent monitor's dispatch lease renewal. Dormant until its cut is made active.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

use gobby_agents::runs::RunReadError;
use gobby_agents::runs::dispatch_refresh::refresh_dispatch_leases;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::telemetry::Telemetry;
use uuid::Uuid;

use super::natives::{NativeContext, NativeEntry};
use super::run_lease::RunLease;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, unhealthy_agents};

pub(super) const ENTRY: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "dispatch-mutex-refresh",
    Some("agents"),
    false,
    step,
)
.cut(unhealthy_agents::CUT, cut_active);

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let missing =
        |what: &str| io::Error::other(format!("the dispatch lease renewal requires {what}"));
    let fence = context.fence.ok_or_else(|| missing("a lease fence"))?;
    let pool = context
        .family
        .ok_or_else(|| missing("a family context"))?
        .serve_pool()
        .ok_or_else(|| missing("the shared serve pool"))?;
    let lease = RunLease::new(pool, fence)
        .ok_or_else(|| missing("the serve pool armed with the lease fence"))?;
    let machine_id = read_machine_id_from_home(context.home)
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| missing("this machine's id"))?;
    Ok(Arc::new(RefreshStep {
        lease,
        machine_id,
        offset: Arc::new(AtomicI64::new(0)),
    }))
}

struct RefreshStep {
    lease: RunLease,
    machine_id: Uuid,
    /// Where the next pass continues in the list of active runs.
    offset: Arc<AtomicI64>,
}

impl NativeStep for RefreshStep {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let lease = self.lease.clone();
        let machine_id = self.machine_id;
        let offset = Arc::clone(&self.offset);
        Box::pin(self.lease.clone().run(async move {
            let started = Instant::now();
            let start = offset.load(Ordering::Relaxed);
            let count = match refresh_dispatch_leases(lease.pool(), machine_id, start).await {
                Ok(pass) => {
                    offset.store(pass.next_offset, Ordering::Relaxed);
                    let telemetry = Telemetry::global();
                    if pass.refreshed > 0 {
                        telemetry.inc_counter(
                            "agent_lifecycle_dispatch_mutex_refreshed_runs_total",
                            &[],
                            pass.refreshed,
                        );
                    }
                    if pass.skipped > 0 {
                        telemetry.inc_counter(
                            "agent_lifecycle_dispatch_mutex_skipped_runs_total",
                            &[],
                            pass.skipped,
                        );
                    }
                    telemetry.observe_histogram(
                        "agent_lifecycle_dispatch_mutex_refresh_seconds",
                        &[],
                        started.elapsed().as_secs_f64(),
                    );
                    pass.refreshed
                }
                // As in Python, a failed pass is logged and the monitor goes on.
                Err(error) => {
                    let class = match &error {
                        RunReadError::Transaction(error) => error.log_class(),
                        _ => "run_row",
                    };
                    tracing::warn!(class, "Failed to refresh active run dispatch leases");
                    0
                }
            };
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: Some(count),
            }
        }))
    }
}
