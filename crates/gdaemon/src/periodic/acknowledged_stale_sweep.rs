//! The agent monitor's independently scoped stale run settlement and sandbox cleanup.

use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gobby_agents::release::record_sandbox_retention;
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_agents::stale::{StaleRunSweep, fail_stale_pending_runs, time_out_stale_runs};
use gobby_core::family::FamilyContext;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::TransactionError;
use gobby_core::write_fence::WriteFence;
use gobby_sessions::mutate::StatusSink;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::natives::{NativeContext, NativeEntry};
use super::run_lease::RunLease;
use super::unhealthy_agents::{self, SweepOwners, active_terminals, held_terminals, sweep_owners};
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, claim_sweep};
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::nodes::agents::sandbox::reaper::SandboxReaper;

pub(crate) mod http;

pub(super) const STEP: &str = "acknowledged-stale-sweep";
const SWEEP_PERIOD: u8 = 10;
const RUNNING_TIMEOUT_MINUTES: i32 = 30;
const PENDING_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const LIVE_PENDING_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
const STILL_TERMINAL: &str = "SELECT id FROM agent_runs WHERE id = $1 AND machine_id = $2
                            AND status IN ('timeout', 'error') FOR UPDATE";

pub(super) const ENTRY: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    STEP,
    Some(claim_sweep::RUN_RECOVERY_FAMILY),
    false,
    step,
)
.cut(unhealthy_agents::CUT, cut_active);

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let missing = |what: &str| io::Error::other(format!("the stale run sweep requires {what}"));
    let fence = context.fence.ok_or_else(|| missing("a lease fence"))?;
    let family = context.family.ok_or_else(|| missing("a family context"))?;
    Ok(Arc::new(build(family, fence)?))
}

fn build(family: &FamilyContext, fence: &WriteFence) -> io::Result<StaleSweep> {
    let missing = |what: &str| io::Error::other(format!("the stale run sweep requires {what}"));
    let pool = family
        .serve_pool()
        .ok_or_else(|| missing("the shared serve pool"))?;
    let lease = RunLease::new(pool, fence)
        .ok_or_else(|| missing("the serve pool armed with the lease fence"))?;
    let delivery = family
        .extension::<Arc<dyn CompletionDelivery>>()
        .ok_or_else(|| missing("completion delivery"))?;
    let machine_id = read_machine_id_from_home(family.home())
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| missing("the local machine ID"))?;
    let worker = family.extension::<WorkerOps<WorkerLink>>();
    let owners = sweep_owners(
        worker.as_deref().cloned(),
        family.extension::<SpawnOccupancy>(),
    );
    Ok(StaleSweep {
        lease,
        machine_id,
        delivery: Arc::clone(delivery.as_ref()),
        sessions: gobby_sessions::status_sink(family),
        owners: owners.map(Arc::new),
        sandbox: SandboxReaper::new(family.home().to_owned(), &std::env::vars().collect()),
        state: Arc::new(Mutex::new(SweepState {
            until_due: SWEEP_PERIOD,
            awaiting_handoff: BTreeSet::new(),
        })),
    })
}

struct SweepState {
    until_due: u8,
    awaiting_handoff: BTreeSet<Uuid>,
}

#[derive(Clone)]
struct StaleSweep {
    lease: RunLease,
    machine_id: Uuid,
    sessions: StatusSink,
    delivery: Arc<dyn CompletionDelivery>,
    owners: Option<Arc<SweepOwners<WorkerOps<WorkerLink>>>>,
    sandbox: SandboxReaper,
    state: Arc<Mutex<SweepState>>,
}

impl NativeStep for StaleSweep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let sweep = self.clone();
        Box::pin(
            self.lease
                .clone()
                .run(async move { sweep.tick(stop).await }),
        )
    }
}

impl StaleSweep {
    async fn tick(&self, stop: NativeStop) -> NativeOutcome {
        let mut state = self.state.lock().await;
        if *stop.0.borrow() {
            return outcome(0, None);
        }
        if let Some(remaining) = state.until_due.checked_sub(1) {
            state.until_due = remaining;
            return outcome(0, None);
        }
        state.until_due = SWEEP_PERIOD - 1;

        let mut error = None;
        match self.time_out_running(RUNNING_TIMEOUT_MINUTES).await {
            Ok(sweep) => {
                state.awaiting_handoff.extend(sweep.timed_out);
                if !sweep.failed.is_empty() {
                    error = Some("some stale running runs could not be settled");
                }
            }
            Err(_) => error = Some("stale running runs could not be checked"),
        }
        if *stop.0.borrow() || self.lease.capture().is_err() {
            return outcome(0, error);
        }
        match fail_stale_pending_runs(
            self.lease.pool(),
            self.machine_id,
            SystemTime::now(),
            PENDING_TIMEOUT,
            LIVE_PENDING_TIMEOUT,
        )
        .await
        {
            Ok(settled) => state.awaiting_handoff.extend(settled),
            Err(_) => error = Some("stale pending runs could not be settled"),
        }

        let mut accepted = 0;
        let pending: Vec<_> = state.awaiting_handoff.iter().copied().collect();
        for run_id in pending {
            if *stop.0.borrow() || self.lease.capture().is_err() {
                break;
            }
            match self.still_terminal(run_id).await {
                Ok(true) => {}
                Ok(false) => {
                    state.awaiting_handoff.remove(&run_id);
                    continue;
                }
                Err(_) => {
                    error = Some("settled stale run could not be checked for handoff");
                    break;
                }
            }
            if *stop.0.borrow() || self.lease.capture().is_err() {
                break;
            }
            let handoff = CompletionHandoff::Existing {
                run_id,
                message: None,
            };
            if self.delivery.deliver_completion(handoff).await.is_err() {
                error = Some("stale run completion handoff was refused");
                continue;
            }

            // Once accepted, the delivery owner handles subscriber acknowledgement and retry.
            state.awaiting_handoff.remove(&run_id);
            accepted += 1;
            if self.reap(run_id, &stop).await.is_err() {
                error = Some("stale run sandbox cleanup failed");
            }
        }
        outcome(accepted, error)
    }

    async fn time_out_running(&self, timeout_minutes: i32) -> Result<StaleRunSweep, RunReadError> {
        let pool = self.lease.pool();
        let terminals = active_terminals(pool, self.machine_id).await?;
        let held = held_terminals(self.owners.as_deref(), &terminals).await;
        time_out_stale_runs(
            pool,
            Arc::clone(&self.sessions),
            self.machine_id,
            timeout_minutes,
            &held,
        )
        .await
    }

    async fn still_terminal(&self, run_id: Uuid) -> Result<bool, TransactionError> {
        self.lease
            .pool()
            .fenced_transaction(None, async |tx| {
                Ok(tx
                    .query_opt(STILL_TERMINAL, &[&run_id, &self.machine_id])
                    .await?
                    .is_some())
            })
            .await
    }

    async fn reap(&self, run_id: Uuid, stop: &NativeStop) -> anyhow::Result<()> {
        if *stop.0.borrow() || self.lease.capture().is_err() || !self.still_terminal(run_id).await?
        {
            return Ok(());
        }
        let sandbox = self.sandbox.clone();
        let lease = self.lease.clone();
        let stop = stop.clone();
        let reaped = tokio::task::spawn_blocking(move || {
            if *stop.0.borrow() || lease.capture().is_err() {
                Ok(None)
            } else {
                sandbox.reap_terminal_run(run_id).map(Some)
            }
        })
        .await??;
        if let Some(reaped) = reaped {
            self.lease
                .pool()
                .fenced_transaction(None, async |tx| {
                    if tx
                        .query_opt(STILL_TERMINAL, &[&run_id, &self.machine_id])
                        .await?
                        .is_some()
                    {
                        record_sandbox_retention(tx, run_id, &reaped.retained, reaped.violations)
                            .await?;
                    }
                    Ok::<_, TransactionError>(())
                })
                .await?;
        }
        Ok(())
    }
}

fn outcome(count: u64, error: Option<&str>) -> NativeOutcome {
    NativeOutcome {
        ok: error.is_none(),
        error: error.map(str::to_owned),
        next_delay: None,
        count: Some(count),
    }
}
