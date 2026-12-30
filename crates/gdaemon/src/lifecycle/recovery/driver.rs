//! The recovery driver: it captures each spawn's round before the spawn and runs the worker
//! order over the worker channel once the initialize phases are done.
//! The order itself lives in `order`, with the barrier's two slots and the cron slot below it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use gobby_core::bootstrap::RunMode;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{ActivationEntry, SpawnKind};
#[cfg(unix)]
use gobby_core::family::lifecycle::{StartFailure, run_after_healthy};
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot, Registration, StepTiming};
use gobby_core::startup_step::StepOutcome;

use super::SlotSpec;
use crate::front_door::FrontDoorState;
#[cfg(unix)]
use crate::front_door::worker_admission::AdmissionHandle;
use crate::front_door::worker_admission::AdmissionWriter;
use crate::lifecycle::backend::SupervisorExit;
use crate::lifecycle::ownership::{OwnerKey, OwnerSelection, OwnerSnapshot};
use crate::startup::progress::StartupProgress;

#[path = "order.rs"]
mod order;

pub use order::reclassify_fenced_runs;

pub(crate) use order::has_no_work;

/// The completed slots of one no-worker recovery round, bound to its generation and lease.
/// Before admitting work, compare the generation and epoch with the current held lease and
/// check for a committed stop. A skipped slot never satisfies an admission prerequisite.
#[derive(Debug)]
pub struct NoWorkerRecoveryOutcome {
    generation: u64,
    lease_epoch: Option<i64>,
    succeeded: Vec<RecoverySlot>,
    failed: Vec<RecoverySlot>,
    retryable: bool,
}

impl NoWorkerRecoveryOutcome {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The epoch of the held write fence, or `None` for an unfenced node. `None` cannot admit
    /// fenced work.
    pub fn lease_epoch(&self) -> Option<i64> {
        self.lease_epoch
    }

    /// Skipped slots are absent.
    pub fn succeeded(&self) -> &[RecoverySlot] {
        &self.succeeded
    }

    pub fn failed(&self) -> &[RecoverySlot] {
        &self.failed
    }

    /// A retryable native recovery slot failed. This is an intermediate round.
    pub fn retryable(&self) -> bool {
        self.retryable
    }

    /// Only optional Dream reconciliation remains in this admitted generation.
    pub(crate) fn retrying_dream_only(&self) -> bool {
        self.retryable && self.failed == [RecoverySlot::MemoryDreamReconcile]
    }
}

/// Runs the recovery order for each spawn of one supervisor process.
pub struct RecoveryDriver {
    admission: Option<AdmissionWriter>,
    cron_lease: Mutex<Option<Arc<crate::cron_runtime::CronLease>>>,
    /// The compiled order.
    order: &'static [SlotSpec],
    /// The frozen native registrations.
    native: Vec<Registration>,
    owners: OnceLock<Arc<OwnerSnapshot>>,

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
    /// Activation entry indices whose recovery completion ran in this lease lifetime.
    completed_entries: Mutex<HashSet<usize>>,
    /// The resolved horizon of the spawn now running.
    current_horizon: AtomicI64,
    /// A released lifetime ends the initial start horizon, even before the first spawn.
    lifetime_released: AtomicBool,
    /// Required recovery is ready in the current workerless lease lifetime.
    native_recovery_ready: AtomicBool,
    /// The runs a slot's step held instead of settling, by slot, with the spawn that held them.
    held: Mutex<(u64, BTreeMap<RecoverySlot, Vec<String>>)>,
    pub(crate) monitor_readiness: crate::periodic::readiness::MonitorReadiness,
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
            cron_lease: Mutex::new(None),
            order,
            native,
            owners: OnceLock::new(),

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
            completed_entries: Mutex::new(HashSet::new()),
            current_horizon: AtomicI64::new(start_horizon_ms),
            lifetime_released: AtomicBool::new(false),
            native_recovery_ready: AtomicBool::new(false),
            held: Mutex::new((0, BTreeMap::new())),
            monitor_readiness: Default::default(),
        }
    }

    pub(crate) fn install_owners(&self, owners: Arc<OwnerSnapshot>) {
        let installed = self.owners.get_or_init(|| Arc::clone(&owners));
        assert!(
            Arc::ptr_eq(installed, &owners),
            "recovery owners are already installed"
        );
    }

    fn owner_for(&self, slot: RecoverySlot) -> OwnerSelection {
        self.owners.get().map_or(OwnerSelection::Legacy, |owners| {
            owners.selection(OwnerKey::Recovery(slot))
        })
    }

    pub(crate) fn owners(&self) -> Option<&OwnerSnapshot> {
        self.owners.get().map(Arc::as_ref)
    }

    pub(crate) fn serve_pool(&self) -> Option<Arc<gobby_core::postgres_pool::Pool>> {
        self.ctx.serve_pool()
    }

    fn registration_for(&self, slot: RecoverySlot) -> Option<&Registration> {
        let family = match self.owner_for(slot) {
            OwnerSelection::Legacy => None,
            OwnerSelection::Python => return None,
            OwnerSelection::Native(family) => Some(family),
        };
        self.native
            .iter()
            .find(|entry| entry.slot == slot && family.is_none_or(|family| entry.family == family))
    }

    pub(crate) fn missing_periodic_slots(&self) -> Vec<RecoverySlot> {
        crate::periodic::owners::missing_recovery_slots(self.order, self.mode, |slot| {
            self.registration_for(slot).is_some()
                || (slot == RecoverySlot::CronScheduler
                    && matches!(self.owner_for(slot), OwnerSelection::Native(_))
                    && self
                        .cron_lease
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_some())
        })
    }

    pub fn with_admission(mut self, writer: AdmissionWriter) -> Self {
        self.admission = Some(writer);
        self
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    pub(crate) fn worker_serving(&self) {
        if let Some(writer) = &self.admission {
            writer.worker_serving(self.round().n);
        }
    }

    pub(crate) fn reset_admission(&self) {
        if let Some(writer) = &self.admission {
            writer.reset(self.round().n);
        }
    }

    pub(crate) async fn reset_admission_after_commits(&self, deadline: tokio::time::Instant) {
        if let Some(writer) = &self.admission {
            writer.reset_after_commits(self.round().n, deadline).await;
        }
    }

    pub(crate) fn close_interaction_finalization(&self) {
        if let Some(writer) = &self.admission {
            writer.close_interaction_finalization(self.round().n);
        }
    }

    pub(crate) fn commit_stop(&self) {
        if let Some(writer) = &self.admission {
            writer.commit_stop();
        }
    }

    #[cfg(unix)]
    pub(crate) fn startup_entries(
        &self,
        session: &crate::lifecycle::worker_handshake::WorkerSession,
    ) -> Vec<ActivationEntry<FrontDoorState>> {
        self.entries
            .iter()
            .copied()
            .filter(|entry| self.startup_entry_proven(entry, session))
            .collect()
    }

    fn startup_entry_proven(
        &self,
        entry: &ActivationEntry<FrontDoorState>,
        session: &crate::lifecycle::worker_handshake::WorkerSession,
    ) -> bool {
        self.owners().is_none_or(|owners| {
            owners.startup_proven(
                entry.family.name(),
                session.generation(),
                session.owner_proof(),
            )
        })
    }

    /// Runs the proven activation hooks after a generation completes recovery cleanly.
    #[cfg(unix)]
    pub(crate) async fn run_after_healthy(
        &self,
        entries: &[ActivationEntry<FrontDoorState>],
    ) -> Result<(), StartFailure> {
        run_after_healthy(entries, &self.ctx).await.map(|_| ())
    }

    /// Marks the row pending, computes and stores the round, and resets this attempt's
    /// progress.
    pub fn begin_round(&self, row: &dyn RecoveryRow) -> Round {
        row.pending();
        let spawned = self.spawned.load(Ordering::SeqCst);
        let released = self.lifetime_released.load(Ordering::SeqCst);
        let round = Round {
            n: spawned + 1,
            kind: if spawned == 0 {
                SpawnKind::FirstStart
            } else {
                SpawnKind::Respawn
            },
            horizon: if spawned == 0 && !released {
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

    /// Observes the current recovery generation, which lease retirement resets before admission.
    pub fn progress_watch(
        &self,
    ) -> tokio::sync::watch::Receiver<gobby_core::recovery_step::Reached> {
        self.progress.subscribe()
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

    /// The runs each slot of the stored round's spawn held instead of settling, as status
    /// lines; empty when no slot of that spawn held a run.
    pub fn held(&self) -> BTreeMap<RecoverySlot, Vec<String>> {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if held.0 != self.round().n {
            return BTreeMap::new();
        }
        held.1.clone()
    }

    /// Records the runs `slot` held in spawn `n`, replacing what an earlier spawn recorded.
    fn record_held(&self, n: u64, slot: RecoverySlot, lines: Vec<String>) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if held.0 != n {
            *held = (n, BTreeMap::new());
        }
        held.1.insert(slot, lines);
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

    pub(crate) async fn note_child_exited_after_commits(
        &self,
        row: &dyn RecoveryRow,
        deadline: tokio::time::Instant,
    ) {
        self.reset_admission_after_commits(deadline).await;
        row.pending();
    }

    /// The stored round's worker was reaped: an exit status was read for it. A caller that
    /// only dropped the child, without reaping it, never calls this.
    #[cfg(unix)]
    pub(crate) fn note_worker_reaped(&self) {
        if let Some(writer) = &self.admission {
            writer.worker_exited(self.round().n);
        }
    }

    /// A supervisor lease lifetime ended, so its worker's recovery row goes back to pending
    /// on every exit. A standby or a lost lease also forgets the once-per-process successes
    /// and the recovery completion, so the next spawn drains from its own phase end.
    pub fn after_lifetime(&self, exit: &anyhow::Result<SupervisorExit>, row: &dyn RecoveryRow) {
        self.native_recovery_ready.store(false, Ordering::SeqCst);
        row.pending();
        if matches!(
            exit,
            Ok(SupervisorExit::Standby | SupervisorExit::LeaseLost)
        ) {
            self.forget_lifetime();
        }
    }

    fn forget_lifetime(&self) {
        self.once_done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.completed_entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.lifetime_released.store(true, Ordering::SeqCst);
        self.native_recovery_ready.store(false, Ordering::SeqCst);
    }

    pub(crate) fn install_epoch_retirement(
        self: &Arc<Self>,
        lease: &mut crate::lease::ActiveDaemonLease,
    ) {
        let driver = Arc::clone(self);
        lease.on_fresh_epoch(move || {
            driver.progress.begin_attempt(0);
            driver.forget_lifetime();
        });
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
            .registration_for(slot)
            .is_some_and(|entry| entry.timing == StepTiming::OncePerProcess);
        if once {
            self.once_done
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(slot);
        }
    }
}
