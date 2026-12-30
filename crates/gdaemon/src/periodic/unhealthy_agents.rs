//! The agent monitor's native unhealthy-run sweep (#26965), in the place of the worker's
//! `unhealthy-agents` step (`lifecycle_monitor.py:399`).
//!
//! One monitor pass is Python's `check_unhealthy_agents` (`agent_health.py`): the local sweep
//! ([`gobby_agents::unhealthy`]), then the remote run reconcile, which Python runs at the end
//! of the same pass in its own try. The reconcile stays Python's: the step asks for it through
//! one worker op, [`RECONCILE_OP`], after each pass that read its runs (condition A1).
//!
//! - A pass that cannot read its runs fails the step with a fixed text, so the rest of the
//!   monitor pass is skipped, as Python's raised sweep skips it. No op is called.
//! - A pass that lost its lease fails the step and calls no op (#27285).
//! - A failed or unanswered op is logged by its code only. The pass's own result stands.
//! - With no worker ops the pass still runs, and the missing op is logged.
//! - A run whose check failed is logged with its run id and the kind of failure only.
//!
//! The step binds only where the agents family runs Native and its cut is active. No log line
//! carries a pid, an argument, the environment, a payload or a worker message.

use std::future::Future;
use std::io;
use std::sync::Arc;

use gobby_agents::runs::RunReadError;
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_agents::unhealthy::process::SystemProcesses;
use gobby_agents::unhealthy::{Sweep, SweepPass, UnhealthyPorts, UnhealthySweep};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::{SpawnOwners, Uncertain};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::Instant;
use uuid::Uuid;

use super::natives::NativeContext;
use super::run_lease::{self, RunLease};
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop};
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};
use crate::run_cleanup::RunCleanup;
use crate::workspace_effects::owners::CoexistingOwners;

/// The loop-list step the sweep replaces.
pub(crate) const STEP: &str = "unhealthy-agents";

/// The cut the loop list gives the step. The sessions steps share it.
pub(crate) const CUT: &str = "CP-WAVE2-CUT";

/// The worker op that runs the remote run reconcile once. It takes no params and answers
/// `{"available": false}`, or `{"available": true, "cleaned": n}`.
pub(crate) const RECONCILE_OP: &str = "agents.reconcile_remote_runs";

/// The step's error when its pass could not read the machine's runs. The read's own error can
/// quote a row, so it stays out of the outcome and the log.
pub(crate) const PASS_FAILED: &str = "the unhealthy-run sweep could not read its runs";

/// What the daemon gives the sweep beside its pool: the ports over its host terminal and the
/// session-end completion, and the sink for the session status changes an ending makes. The
/// daemon inserts one as a family extension.
pub(crate) struct SweepHost {
    pub(crate) ports: Arc<dyn UnhealthyPorts>,
    pub(crate) sessions: StatusSink,
}

/// The log target of the step's lines.
const TARGET: &str = "gobby.agents";

/// Accepts only [`CUT`]. The sessions steps are active under the same id, so the agents
/// family's Native backend stays the sweep's only switch.
pub(crate) fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CUT
}

/// Builds the step from the lease's context: its write fence, the serve pool that fence
/// arms, the [`SweepHost`] and [`RunCleanup`] extensions and the machine id under the
/// daemon's home. The worker ops extension is optional. Refuses when any other input is
/// missing.
pub(crate) fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let refused = |what: &str| io::Error::other(format!("the unhealthy-run sweep requires {what}"));
    let fence = context.fence.ok_or_else(|| refused("a lease fence"))?;
    let family = context.family.ok_or_else(|| refused("a family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| refused("the shared serve pool"))?;
    let lease = RunLease::new(pool, fence)
        .ok_or_else(|| refused("the serve pool armed with the lease fence"))?;
    let host = family
        .extension::<SweepHost>()
        .ok_or_else(|| refused("the daemon's sweep host"))?;
    let cleanup = family
        .extension::<RunCleanup>()
        .ok_or_else(|| refused("the daemon's run cleanup"))?;
    let machine_id = read_machine_id_from_home(context.home)
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| refused("this machine's id"))?;
    let ops = family.extension::<WorkerOps<WorkerLink>>();
    let owners = sweep_owners(
        ops.as_deref().cloned(),
        family.extension::<SpawnOccupancy>(),
    )
    .map(Arc::new);
    Ok(Arc::new(SweepStep {
        lease,
        host,
        cleanup,
        machine_id,
        ops,
        owners,
        sweep: Arc::new(Mutex::new(UnhealthySweep::default())),
    }))
}

/// The bound step. Its [`UnhealthySweep`] carries what one pass remembers for the next, so a
/// run is one pass at a time.
struct SweepStep {
    lease: RunLease,
    host: Arc<SweepHost>,
    cleanup: Arc<RunCleanup>,
    machine_id: Uuid,
    ops: Option<Arc<WorkerOps<WorkerLink>>>,
    owners: Option<Arc<SweepOwners<WorkerOps<WorkerLink>>>>,
    sweep: Arc<Mutex<UnhealthySweep>>,
}

impl NativeStep for SweepStep {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let lease = self.lease.clone();
        let host = Arc::clone(&self.host);
        let cleanup = Arc::clone(&self.cleanup);
        let machine_id = self.machine_id;
        let ops = self.ops.clone();
        let owners = self.owners.clone();
        let sweep = Arc::clone(&self.sweep);
        Box::pin(self.lease.clone().run(async move {
            let mut sweep = sweep.lock().await;
            let pass = async {
                let pool = lease.pool();
                cleanup.reap_orphans(machine_id).await;
                let terminals = active_terminals(pool, machine_id).await?;
                let held = held_terminals(owners.as_deref(), &terminals).await;
                let swept = sweep
                    .pass(&Sweep {
                        pool,
                        sessions: host.sessions.clone(),
                        machine_id,
                        ports: host.ports.as_ref(),
                        processes: &SystemProcesses,
                        held_terminals: &held,
                        checked_terminals: &terminals,
                    })
                    .await?;
                cleanup.clean(&swept).await;
                // The pass ends with this check and awaits nothing after it, so nothing comes
                // between it and the op `monitor_pass` then calls.
                match lease.capture() {
                    Ok(_) => Ok(swept),
                    Err(stale) => Err(RunReadError::Transaction(TransactionError::Stale(stale))),
                }
            };
            monitor_pass(pass, lease.pool(), ops.as_deref()).await
        }))
    }
}

/// The terminals of this machine's active runs, which the pass then reads as its own.
pub(crate) async fn active_terminals(
    pool: &Pool,
    machine_id: Uuid,
) -> Result<Vec<Uuid>, RunReadError> {
    pool.read_snapshot(async |tx| {
        let rows = tx
            .query(
                "SELECT DISTINCT terminal_id FROM agent_runs
                 WHERE status IN ('pending', 'running') AND machine_id = $1
                   AND terminal_id IS NOT NULL",
                &[&machine_id],
            )
            .await
            .map_err(RunReadError::from)?;
        Ok(rows.iter().map(|row| row.get::<_, Uuid>(0)).collect())
    })
    .await
}

/// The owner set the sweep asks: the worker's answer alone while the daemon has no native
/// spawn occupancy, since no native spawn exists then; the worker's answer joined with that
/// occupancy when it has one, as the session-end decision asks it.
pub(crate) enum SweepOwners<P> {
    Worker(P),
    Coexisting(CoexistingOwners<P>),
}

impl<P: SpawnOwners> SpawnOwners for SweepOwners<P> {
    async fn workspace_spawns_in_flight(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        match self {
            Self::Worker(python) => python.workspace_spawns_in_flight(ids).await,
            Self::Coexisting(owners) => owners.workspace_spawns_in_flight(ids).await,
        }
    }

    async fn terminal_spawns_in_doubt(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        match self {
            Self::Worker(python) => python.terminal_spawns_in_doubt(ids).await,
            Self::Coexisting(owners) => owners.terminal_spawns_in_doubt(ids).await,
        }
    }
}

/// Builds the [`SweepOwners`] from the worker ops and the native spawn occupancy the family
/// context carries (O1-O3). Without the occupancy extension no native spawn exists, because
/// every native spawn claim takes its occupancy from that extension, so the worker answers
/// alone. An occupancy that is present but not ready answers uncertain, so every terminal is
/// held. Without worker ops there is no owner set, and every terminal is held.
pub(crate) fn sweep_owners<P>(
    python: Option<P>,
    native: Option<Arc<SpawnOccupancy>>,
) -> Option<SweepOwners<P>> {
    let python = python?;
    Some(match native {
        Some(native) => SweepOwners::Coexisting(CoexistingOwners { python, native }),
        None => SweepOwners::Worker(python),
    })
}

/// The terminals one pass holds (sec-23402-5140-held-H): those of `terminals`, the pass's
/// own active runs' terminals from its terminal read, whose spawn `owners` says is in doubt.
/// `owners` is [`SweepOwners`]. It is asked once per pass and never cached. The pass also
/// leaves any dead terminal outside `terminals`, which it never asked about.
///
/// With no owners, or an answer that is uncertain or names a terminal outside `terminals`,
/// every terminal in `terminals` is held, never part of them, and one fixed-text line is
/// logged with no id and no error text.
pub(crate) async fn held_terminals<S: SpawnOwners>(
    owners: Option<&S>,
    terminals: &[Uuid],
) -> Vec<Uuid> {
    if terminals.is_empty() {
        return Vec::new();
    }
    let answer = match owners {
        Some(owners) => owners.terminal_spawns_in_doubt(terminals).await.ok(),
        None => None,
    };
    match answer {
        Some(held) if held.iter().all(|terminal| terminals.contains(terminal)) => held,
        _ => {
            tracing::warn!(
                target: TARGET,
                "the unhealthy-run sweep could not check its terminals' spawns, so it holds them all"
            );
            terminals.to_vec()
        }
    }
}

/// One monitor pass: `pass`, then [`RECONCILE_OP`] through `ops` when the pass read its runs.
/// The outcome counts the runs the pass ended and the remote runs the reconcile cleaned.
pub(crate) async fn monitor_pass<C>(
    pass: impl Future<Output = Result<SweepPass, RunReadError>>,
    pool: &Pool,
    ops: Option<&WorkerOps<C>>,
) -> NativeOutcome
where
    C: WorkerChannel + Send + 'static,
{
    let ops = ops.map(|ops| ops.under_lease(pool));
    let pass = match pass.await {
        // The op ends runs of its own, so a pass that lost its lease must not call it.
        Ok(_) if FenceCapture::current_refused() => return run_lease::lost(),
        Err(RunReadError::Transaction(TransactionError::Stale(_))) => return run_lease::lost(),
        Ok(pass) => pass,
        Err(_) => {
            tracing::warn!(target: TARGET, "{PASS_FAILED}");
            return NativeOutcome {
                ok: false,
                error: Some(PASS_FAILED.to_owned()),
                next_delay: None,
                count: None,
            };
        }
    };
    for (run_id, kind) in &pass.failed {
        tracing::warn!(
            target: TARGET,
            run_id = %run_id,
            kind,
            "the unhealthy-run sweep could not check a run"
        );
    }
    let cleaned = match &ops {
        Some(ops) => reconcile(ops).await,
        None => {
            tracing::warn!(
                target: TARGET,
                "the remote run reconcile was skipped: no worker ops"
            );
            0
        }
    };
    NativeOutcome {
        ok: true,
        error: None,
        next_delay: None,
        count: u64::try_from(pass.ended.len())
            .ok()
            .map(|ended| ended.saturating_add(cleaned)),
    }
}

/// The remote runs one [`RECONCILE_OP`] cleaned. Anything but a counted reply counts none and
/// is logged by its code only.
async fn reconcile<C>(ops: &WorkerOps<C>) -> u64
where
    C: WorkerChannel + Send + 'static,
{
    let reply = ops
        .invoke(RECONCILE_OP, json!({}), Instant::now() + INVOKE_DEADLINE)
        .await;
    let code = match reply {
        Ok(reply) => match (reply.get("available"), reply.get("cleaned")) {
            (Some(Value::Bool(true)), Some(cleaned)) => match cleaned.as_u64() {
                Some(cleaned) => return cleaned,
                None => "malformed_reply",
            },
            (Some(Value::Bool(false)), _) => return 0,
            _ => "malformed_reply",
        },
        Err(error) => op_error_code(&error),
    };
    tracing::warn!(
        target: TARGET,
        code,
        "the remote run reconcile did not answer with a count"
    );
    0
}

/// A fixed code for each op failure. A failed op's worker message stays out of the log.
const fn op_error_code(error: &OpError) -> &'static str {
    match error {
        OpError::NotServing => "not_serving",
        OpError::UnknownCommand => "unknown_command",
        OpError::OpFailed(_) => "op_failed",
        OpError::Deadline => "deadline",
        OpError::Unwritten => "unwritten",
        OpError::Channel => "channel",
        OpError::Inadmissible => "inadmissible",
    }
}

#[cfg(test)]
#[path = "unhealthy_agents/tests.rs"]
pub(crate) mod tests;
