//! The recovery driver: it captures each spawn's round before the spawn and runs the worker
//! order over the worker channel once the initialize phases are done.
//!
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use gobby_core::bootstrap::RunMode;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{ActivationEntry, SpawnKind, StartFailure, run_after_healthy};
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot, Registration, StepTiming};
use gobby_core::startup_step::StepOutcome;
use serde_json::json;

use super::SlotSpec;
use super::carry::{classification_params, decode_drain, decode_outcome};
use crate::front_door::FrontDoorState;
use crate::front_door::worker_admission::{AdmissionHandle, AdmissionWriter};
use crate::lifecycle::backend::SupervisorExit;
use crate::lifecycle::worker_handshake::{
    ProtocolViolation, WorkerCallError, WorkerChannel, WorkerSession, perform_recovery_invoke,
};
use crate::startup::progress::StartupProgress;

#[path = "order.rs"]
mod order;

#[cfg(test)]
pub(crate) use order::has_no_work;

/// Runs the recovery order for each spawn of one supervisor process.
pub struct RecoveryDriver {
    admission: Option<AdmissionWriter>,
    /// The compiled order.
    order: &'static [SlotSpec],
    /// The frozen native registrations.
    native: Vec<Registration>,
    /// The activation entries whose `before_spawn` runs before each spawn.
    entries: Vec<ActivationEntry<FrontDoorState>>,
    /// The context every native step runs with; its degraded set outlives each worker.
    ctx: FamilyContext,
    /// A clone of serve's progress handle.
    progress: RecoveryProgress,
    /// The bootstrap mode, which decides the hub-only and node-only skips.
    mode: RunMode,
    /// Serve's bind instant.
    start_horizon_ms: i64,
    /// The children spawned in this process.
    spawned: AtomicU64,
    /// The round `begin_round` captured before the spawn.
    round: Mutex<Round>,
    /// The slots whose once-per-process step succeeded in this lease lifetime.
    once_done: Mutex<HashSet<RecoverySlot>>,
    /// Whether recovery completion ran in this lease lifetime.
    completion_sent: AtomicBool,
    /// The resolved horizon of the spawn now running.
    current_horizon: AtomicI64,
    /// The lease lifetimes released in this process.
    lifetimes_released: AtomicU64,
}

/// One spawn's number, kind and restart horizon, captured before the spawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Round {
    pub n: u64,
    pub kind: SpawnKind,
    pub horizon: HorizonRule,
}

/// Which instant a round's drain takes as its restart horizon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HorizonRule {
    /// The bind instant of the start.
    Bind(i64),
    /// The instant this spawn's initialize phases returned.
    PhaseEnd,
}

impl HorizonRule {
    /// `Bind(ms)` gives `ms`; `PhaseEnd` gives the instant at which this spawn's
    /// `initialize_phases` returned, which the handshake passes in.
    pub fn resolve(self, phases_done_ms: i64) -> i64 {
        match self {
            Self::Bind(ms) => ms,
            Self::PhaseEnd => phases_done_ms,
        }
    }
}

/// The slots of one order that failed, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderReport {
    pub failed: Vec<RecoverySlot>,
}

/// The startup row the driver writes. `Sync`, because `run_order` holds `&dyn RecoveryRow`
/// across awaits inside the supervisor future that `tokio::spawn` runs.
pub trait RecoveryRow: Sync {
    fn pending(&self);
    fn ready(&self);
    fn record(&self, name: &'static str, outcome: StepOutcome);
}

/// The process's startup row. A recovery record is a spawn record, which each spawn clears.
impl RecoveryRow for StartupProgress {
    fn pending(&self) {
        self.mark_recovery_pending();
    }

    fn ready(&self) {
        self.mark_recovery_ready();
    }

    fn record(&self, name: &'static str, outcome: StepOutcome) {
        self.record_recovery_step(name, outcome);
    }
}

impl RecoveryDriver {
    pub fn new(
        order: &'static [SlotSpec],
        native: Vec<Registration>,
        entries: Vec<ActivationEntry<FrontDoorState>>,
        ctx: FamilyContext,
        progress: RecoveryProgress,
        mode: RunMode,
        start_horizon_ms: i64,
    ) -> Self {
        Self {
            admission: None,
            order,
            native,
            entries,
            ctx,
            progress,
            mode,
            start_horizon_ms,
            spawned: AtomicU64::new(0),
            round: Mutex::new(Round {
                n: 0,
                kind: SpawnKind::Respawn,
                horizon: HorizonRule::PhaseEnd,
            }),
            once_done: Mutex::new(HashSet::new()),
            completion_sent: AtomicBool::new(false),
            current_horizon: AtomicI64::new(start_horizon_ms),
            lifetimes_released: AtomicU64::new(0),
        }
    }

    pub fn with_admission(mut self, writer: AdmissionWriter) -> Self {
        self.admission = Some(writer);
        self
    }

    pub(crate) fn admission_for_round(&self) -> Option<(AdmissionHandle, u64)> {
        self.admission
            .as_ref()
            .map(|writer| (writer.handle(), self.round().n))
    }

    pub(crate) fn listener_bound(&self) {
        if let Some(writer) = &self.admission {
            writer.bound(self.round().n);
        }
    }

    pub(crate) fn reset_admission(&self) {
        if let Some(writer) = &self.admission {
            writer.reset(self.round().n);
        }
    }

    /// Runs the activation hooks after a generation completes recovery cleanly.
    pub(crate) async fn run_after_healthy(&self) -> Result<(), StartFailure> {
        run_after_healthy(&self.entries, &self.ctx)
            .await
            .map(|_| ())
    }

    /// Marks the row pending, computes and stores the round, and resets this attempt's
    /// progress.
    pub fn begin_round(&self, row: &dyn RecoveryRow) -> Round {
        row.pending();
        let spawned = self.spawned.load(Ordering::SeqCst);
        let released = self.lifetimes_released.load(Ordering::SeqCst);
        let round = Round {
            n: spawned + 1,
            kind: if spawned == 0 {
                SpawnKind::FirstStart
            } else {
                SpawnKind::Respawn
            },
            horizon: if spawned == 0 && released == 0 {
                HorizonRule::Bind(self.start_horizon_ms)
            } else {
                HorizonRule::PhaseEnd
            },
        };
        *self.round.lock().unwrap_or_else(PoisonError::into_inner) = round;
        self.reset_admission();
        self.progress.begin_attempt(round.n);
        round
    }

    /// The stored round.
    pub fn round(&self) -> Round {
        *self.round.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The slots the stored round's spawn has succeeded so far; empty when the published
    /// progress belongs to another spawn.
    pub fn succeeded(&self) -> BTreeSet<RecoverySlot> {
        let reached = self.progress.current();
        if reached.spawn != self.round().n {
            return BTreeSet::new();
        }
        reached.succeeded.into_iter().collect()
    }

    /// The resolved restart horizon of the running spawn.
    pub fn current_horizon(&self) -> i64 {
        self.current_horizon.load(Ordering::SeqCst)
    }

    /// Counts a spawned child; the stored round is not touched.
    pub fn note_spawned(&self) {
        self.spawned.fetch_add(1, Ordering::SeqCst);
    }

    /// The child's exit was observed: the row goes back to pending before any backoff.
    pub fn note_child_exited(&self, row: &dyn RecoveryRow) {
        self.reset_admission();
        row.pending();
    }

    /// The stored round's worker was reaped: an exit status was read for it. A caller that
    /// only dropped the child, without reaping it, never calls this.
    pub(crate) fn note_worker_reaped(&self) {
        if let Some(writer) = &self.admission {
            writer.worker_exited(self.round().n);
        }
    }

    /// A supervisor lease lifetime ended, so its worker's recovery row goes back to pending
    /// on every exit. A standby or a lost lease also forgets the once-per-process successes
    /// and the recovery completion, so the next spawn drains from its own phase end.
    pub fn after_lifetime(&self, exit: &anyhow::Result<SupervisorExit>, row: &dyn RecoveryRow) {
        row.pending();
        if matches!(
            exit,
            Ok(SupervisorExit::Standby | SupervisorExit::LeaseLost)
        ) {
            self.once_done
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            self.completion_sent.store(false, Ordering::SeqCst);
            self.lifetimes_released.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Whether the once-per-process step in `slot` already succeeded in this lease lifetime.
    fn already_done(&self, slot: RecoverySlot) -> bool {
        self.once_done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&slot)
    }

    /// Remembers that the native step in `slot` succeeded, when it runs once per process. It is
    /// called only where the step's output was its slot's required variant.
    fn remember(&self, slot: RecoverySlot) {
        let once = self
            .native
            .iter()
            .any(|native| native.slot == slot && native.timing == StepTiming::OncePerProcess);
        if once {
            self.once_done
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(slot);
        }
    }
}

/// Runs one periodic reconciliation pass over the worker's fenced runs.
pub async fn reclassify_fenced_runs<C: WorkerChannel>(
    driver: &RecoveryDriver,
    channel: &mut C,
    session: &mut WorkerSession,
) -> Result<u64, WorkerCallError> {
    let fenced =
        perform_recovery_invoke(channel, session, "recovery.fenced_run_ids", json!({})).await?;
    let run_ids: Vec<String> = serde_json::from_value(fenced)
        .map_err(|_| WorkerCallError::Protocol(ProtocolViolation::Malformed))?;
    if run_ids.is_empty() {
        return Ok(0);
    }

    let drain = perform_recovery_invoke(
        channel,
        session,
        "recovery.hook_inbox_drain",
        json!({ "restart_horizon_ms": driver.current_horizon() }),
    )
    .await?;
    let drain = decode_drain(&drain).map_err(WorkerCallError::Protocol)?;
    let outcome = perform_recovery_invoke(
        channel,
        session,
        "recovery.hook_barrier_classification",
        classification_params(&drain),
    )
    .await?;
    let outcome = decode_outcome(&outcome).map_err(WorkerCallError::Protocol)?;
    if !outcome.settled {
        return Ok(0);
    }

    let reconciled = perform_recovery_invoke(
        channel,
        session,
        "recovery.agent_run_reconciliation",
        json!({ "run_ids": run_ids, "excluded_run_ids": [] }),
    )
    .await?;
    reconciled
        .as_u64()
        .ok_or(WorkerCallError::Protocol(ProtocolViolation::Malformed))
}
