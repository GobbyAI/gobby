//! The recovery driver: it captures each spawn's round before the spawn and runs the worker
//! order over the worker channel once the initialize phases are done.
//!
//! Each slot is isolated: a failed slot is logged and recorded, and every later slot still
//! runs. The drain's and the classification's results are carried to the later slots, with
//! the barrier's provenance and its one completeness value. A crash-class call error or a
//! native fatal error ends the order at once; an incomplete barrier ends the attempt only
//! after every slot was processed.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::bootstrap::RunMode;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{
    ActivationEntry, HookError, SpawnKind, StartFailure, run_before_spawn, run_recovery_complete,
};
use gobby_core::recovery_step::{
    BarrierOutcome, BarrierProvenance, DrainFields, RecoveryProgress, RecoverySlot, Registration,
    StepInput, StepOutput, StepTiming, barrier_complete,
};
use gobby_core::startup_step::StepOutcome;
use serde_json::{Value, json};

use super::SlotSpec;
use super::carry::{
    CallClass, StepRecords, agent_run_params, barrier_complete_params, classification_params,
    classify, decode_drain, decode_outcome, decode_ready, decode_records, hold_params,
    queued_hold_params, session_params,
};
use super::cron::{CRON_RECONCILE_MALFORMED, CRON_RECONCILE_OP, HeldRun, decode_cron_output};
use crate::front_door::FrontDoorState;
use crate::front_door::worker_admission::{AdmissionHandle, AdmissionState, AdmissionWriter};
use crate::lifecycle::backend::SupervisorExit;
use crate::lifecycle::worker_handshake::{
    ProtocolViolation, WorkerCallError, WorkerChannel, WorkerSession, perform_recovery_invoke,
};
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError};
use crate::startup::progress::{PUBLIC_STEP_NAMES, StartupProgress, UNNAMED_STEP};

/// The degraded-set name an incomplete barrier marks, until a complete barrier clears it.
const BARRIER_DEGRADED: &str = "hook_replay_barrier";
/// The prefix every recovery op name carries.
const OP_PREFIX: &str = "recovery.";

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
    /// The runs a slot's step held instead of settling, by slot, with the spawn that held them.
    held: Mutex<(u64, BTreeMap<RecoverySlot, Vec<String>>)>,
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
#[derive(Debug, PartialEq, Eq)]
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

/// The barrier as the order holds it once the classification slot is processed.
struct Carry {
    provenance: BarrierProvenance,
    outcome: BarrierOutcome,
    /// The one predicate every barrier-dependent input reads, computed once.
    complete: bool,
}

impl Carry {
    /// The carry after a failed drain or classification.
    fn failed() -> Self {
        Self {
            provenance: BarrierProvenance::Failed,
            outcome: BarrierOutcome::fail_closed(),
            complete: false,
        }
    }

    /// The carry after a classification that returned `outcome`.
    fn returned(outcome: BarrierOutcome) -> Self {
        let complete = barrier_complete(BarrierProvenance::Succeeded, &outcome);
        Self {
            provenance: BarrierProvenance::Succeeded,
            outcome,
            complete,
        }
    }
}

/// One order's running state.
struct OrderState {
    n: u64,
    kind: SpawnKind,
    horizon: i64,
    /// This attempt's failed slots, its pre-spawn failures first.
    failed: Vec<RecoverySlot>,
    /// The drain's fields, once the drain returned them.
    drain: Option<DrainFields>,
    /// `None` until the classification slot is processed.
    carry: Option<Carry>,
}

impl OrderState {
    fn input(&self) -> StepInput<'_> {
        StepInput {
            spawn: self.kind,
            restart_horizon_ms: self.horizon,
            drain: self.drain.as_ref(),
            outcome: self.carry.as_ref().map(|carry| &carry.outcome),
            barrier: self.carry.as_ref().map(|carry| carry.provenance),
            barrier_complete: self.carry.as_ref().map(|carry| carry.complete),
        }
    }

    /// Whether the barrier is complete: false until the classification slot is processed.
    fn barrier_complete(&self) -> bool {
        self.carry.as_ref().is_some_and(|carry| carry.complete)
    }

    /// The params of a slot past the barrier. Each barrier consumer takes the carried
    /// outcome's lists, the one completeness value and, for the session step, the restart
    /// horizon; any other slot takes none. The classification slot always sets the carry
    /// before these slots, so the fail-closed outcome only stands in for a carry that is not
    /// there.
    fn carried_params(&self, slot: RecoverySlot) -> Value {
        let complete = self.carry.as_ref().map(|carry| carry.complete);
        let fail_closed;
        let outcome = match self.carry.as_ref() {
            Some(carry) => &carry.outcome,
            None => {
                fail_closed = BarrierOutcome::fail_closed();
                &fail_closed
            }
        };
        match slot {
            RecoverySlot::RestartSessionReconciliation => {
                session_params(outcome, complete, self.horizon)
            }
            RecoverySlot::DeadHandoffResume | RecoverySlot::PipelineRecovery => {
                hold_params(complete, &outcome.queued_session_ids)
            }
            RecoverySlot::WakeReplayOpen | RecoverySlot::CompletionSubscriberRecovery => {
                queued_hold_params(&outcome.queued_session_ids)
            }
            RecoverySlot::AgentRunReconciliation => {
                agent_run_params(complete, &outcome.queued_run_ids)
            }
            RecoverySlot::AgentLifecycleMonitor => barrier_complete_params(complete),
            _ => json!({}),
        }
    }

    /// The barrier slot an incomplete barrier names: the drain when it gave no fields,
    /// otherwise the classification.
    fn incomplete_step(&self) -> &'static str {
        if self.drain.is_none() {
            RecoverySlot::HookInboxDrain.name()
        } else {
            RecoverySlot::HookBarrierClassification.name()
        }
    }
}

/// How one slot's step ran, when it did not end the order.
enum Ran {
    /// A native step returned this output.
    Native(StepOutput),
    /// A Python op returned this result.
    Python(Value),
    /// The step failed in a way that fails only its slot.
    Failed(String),
    /// Neither a native step nor a Python op fills the slot.
    Skipped,
}

/// The two slots whose steps can deliver, acknowledge or remove a wake. They run only after
/// a complete barrier.
fn delivers_wakes(slot: RecoverySlot) -> bool {
    matches!(
        slot,
        RecoverySlot::WakeReplayOpen | RecoverySlot::CompletionSubscriberRecovery
    )
}

/// The two slots whose replies carry the worker tracker's records for the startup row.
fn reports_records(slot: RecoverySlot) -> bool {
    matches!(
        slot,
        RecoverySlot::AgentLifecycleMonitor | RecoverySlot::PipelineRecovery
    )
}

/// The slots whose start work no longer runs at recovery time: the periodic driver runs their
/// recurring work after admission. With no native step registered, each succeeds with no call,
/// so the groups it gates are admitted.
pub(crate) fn has_no_work(slot: RecoverySlot) -> bool {
    matches!(
        slot,
        RecoverySlot::CoreServices
            | RecoverySlot::SystemAutomationStart
            | RecoverySlot::NodeMachineLocalLifecycle
    )
}

/// The row name of a reported record: the public name it is, or whose per-project form
/// `<name> (<project>)` it is. Any other name is unnamed.
fn row_name(name: &str) -> &'static str {
    let base = name
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .map_or(name, |(base, _)| base);
    PUBLIC_STEP_NAMES
        .iter()
        .find(|public| **public == name || **public == base)
        .copied()
        .unwrap_or(UNNAMED_STEP)
}

/// Records a reply's completed names, then its failed ones, each failure after a warn line
/// with the Python text, which the row never carries.
fn record_on_row(row: &dyn RecoveryRow, records: &StepRecords) {
    for name in &records.completed {
        row.record(row_name(name), StepOutcome::Completed);
    }
    for (name, text) in &records.errors {
        tracing::warn!(
            target: "gobby.lifecycle",
            "recovery record {name} failed: {text}"
        );
        row.record(row_name(name), StepOutcome::Failed);
    }
}

/// The step an op's crash names: the op without its prefix.
fn op_step(op: &'static str) -> &'static str {
    op.strip_prefix(OP_PREFIX).unwrap_or(op)
}

/// A crash-class call error at `step`.
fn crash(step: &'static str, error: WorkerCallError) -> WorkerStartError {
    WorkerStartError::Recovery {
        step,
        cause: RecoveryFailure::Call(error),
    }
}

/// A reply that did not decode, at `op`.
fn undecodable(op: &'static str, violation: ProtocolViolation) -> WorkerStartError {
    crash(op_step(op), WorkerCallError::Protocol(violation))
}

/// The text a slot-failing call error is logged with.
fn describe(error: &WorkerCallError) -> String {
    match error {
        WorkerCallError::OpFailed(body) | WorkerCallError::Refused(body) => {
            format!("{}: {}", body.code, body.message)
        }
        other => format!("{other:?}"),
    }
}

const WRONG_OUTPUT: &str = "the native step returned the wrong output";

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
            held: Mutex::new((0, BTreeMap::new())),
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

    /// Runs the stored round's pre-spawn steps and then each family's `before_spawn`, with
    /// no worker alive. A fatal error stops the pass and is returned for the supervisor to
    /// act on.
    ///
    /// Each pre-spawn slot is published when no native step fills it, succeeded when its step
    /// returned `Done`, and failed otherwise. A failed slot reaches this attempt's readiness
    /// through the progress the worker order starts from. Before any phase ran, a later spawn's
    /// horizon is the instant of this pass.
    pub async fn run_pre_spawn(&self) -> Result<(), StartFailure> {
        let round = self.round();
        let now_ms = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(i64::MAX);
        let input = StepInput {
            spawn: round.kind,
            restart_horizon_ms: round.horizon.resolve(now_ms),
            drain: None,
            outcome: None,
            barrier: None,
            barrier_complete: None,
        };
        for entry in self.order.iter().filter(|entry| entry.slot.pre_spawn()) {
            let slot = entry.slot;
            let Some(registration) = self.native.iter().find(|native| native.slot == slot) else {
                self.progress.publish(round.n, slot);
                continue;
            };
            if self.already_done(slot) {
                self.progress.succeed(round.n, slot);
                continue;
            }
            match registration.step.run(&self.ctx, input).await {
                Ok(StepOutput::Done) => {
                    self.remember(slot);
                    self.progress.succeed(round.n, slot);
                }
                Ok(_) => self.fail_slot(round.n, slot, WRONG_OUTPUT),
                Err(HookError::Ordinary { message }) => {
                    self.ctx.degraded().mark(registration.family);
                    self.fail_slot(round.n, slot, &message);
                }
                Err(HookError::Fatal {
                    message,
                    relaunch_could_clear,
                }) => {
                    self.fail_slot(round.n, slot, &message);
                    return Err(StartFailure {
                        family: registration.family,
                        message,
                        relaunch_could_clear,
                    });
                }
            }
        }
        run_before_spawn(&self.entries, &self.ctx, round.kind)
            .await
            .map(|_| ())
    }

    /// Runs the worker order of `round` over the worker channel.
    ///
    /// Returns the failed slots when the barrier was complete. An incomplete barrier returns
    /// `RecoveryFailure::BarrierIncomplete` once every slot and the readiness op ran and
    /// progress was completed. A crash-class call error, an undecodable reply or a native
    /// fatal error returns at once.
    pub async fn run_order<C: WorkerChannel>(
        &self,
        channel: &mut C,
        session: &mut WorkerSession,
        round: Round,
        phases_done_ms: i64,
        row: &dyn RecoveryRow,
    ) -> Result<OrderReport, WorkerStartError> {
        row.pending();
        self.progress.begin_spawn(round.n);
        let reached = self.progress.current();
        let failed = if reached.spawn == round.n {
            reached.failed
        } else {
            Vec::new()
        };
        let horizon = round.horizon.resolve(phases_done_ms);
        self.current_horizon.store(horizon, Ordering::SeqCst);
        let mut order = OrderState {
            n: round.n,
            kind: round.kind,
            horizon,
            failed,
            drain: None,
            carry: None,
        };
        for entry in self.order {
            let slot = entry.slot;
            if slot.pre_spawn() {
                continue;
            }
            if self.mode_skips(entry) {
                self.progress.publish(order.n, slot);
                continue;
            }
            if delivers_wakes(slot) && !order.barrier_complete() {
                tracing::warn!(
                    target: "gobby.lifecycle",
                    "recovery step {} withheld: the hook replay barrier is incomplete",
                    slot.name()
                );
                self.progress.publish(order.n, slot);
                continue;
            }
            match slot {
                RecoverySlot::HookInboxDrain => {
                    self.drain_slot(entry, channel, session, &mut order).await?;
                }
                RecoverySlot::HookBarrierClassification => {
                    self.classification_slot(entry, channel, session, &mut order)
                        .await?;
                }
                RecoverySlot::CronScheduler => {
                    self.cron_slot(entry, channel, session, &mut order).await?;
                }
                RecoverySlot::RecoveryReady => {
                    self.ready_slot(entry, channel, session, &mut order, row)
                        .await?;
                }
                _ if self.already_done(slot) => {
                    self.succeed_slot(order.n, slot, channel, session).await;
                }
                _ => {
                    let params = order.carried_params(slot);
                    let ran = self
                        .run_slot(entry, channel, session, order.input(), params)
                        .await?;
                    match ran {
                        Ran::Native(StepOutput::Done) => {
                            self.remember(slot);
                            self.succeed_slot(order.n, slot, channel, session).await;
                        }
                        Ran::Python(value) => {
                            if reports_records(slot) {
                                let op = entry.python_op.unwrap_or(slot.name());
                                let records = decode_records(&value)
                                    .map_err(|violation| undecodable(op, violation))?;
                                record_on_row(row, &records);
                            }
                            self.succeed_slot(order.n, slot, channel, session).await;
                        }
                        Ran::Native(_) => self.fail(&mut order, slot, WRONG_OUTPUT),
                        Ran::Failed(reason) => self.fail(&mut order, slot, &reason),
                        Ran::Skipped => self.progress.publish(order.n, slot),
                    }
                }
            }
        }
        self.progress.complete(order.n);
        if !order.barrier_complete() {
            tracing::warn!(
                target: "gobby.lifecycle",
                "recovery attempt failed: the hook replay barrier is incomplete; replacing the worker"
            );
            return Err(WorkerStartError::Recovery {
                step: order.incomplete_step(),
                cause: RecoveryFailure::BarrierIncomplete,
            });
        }
        if let Some(writer) = &self.admission
            && writer.handle().snapshot().state == (AdmissionState::Sealed { complete: true })
        {
            tracing::error!(target: "gobby.lifecycle", generation = order.n, "worker admission sealed: no recovery hold slot succeeded");
        }
        Ok(OrderReport {
            failed: order.failed,
        })
    }

    /// Whether the bootstrap mode skips `entry`.
    fn mode_skips(&self, entry: &SlotSpec) -> bool {
        let node = self.mode == RunMode::Node;
        (entry.hub_only && node) || (entry.node_only && !node)
    }

    async fn succeed_slot<C: WorkerChannel>(
        &self,
        generation: u64,
        slot: RecoverySlot,
        channel: &mut C,
        session: &mut WorkerSession,
    ) {
        self.progress.succeed(generation, slot);
        let opened = self
            .admission
            .as_ref()
            .is_some_and(|writer| writer.slot_ok(generation, slot));
        if opened
            && self.mode != RunMode::Node
            && let Err(error) = perform_recovery_invoke(
                channel,
                session,
                "services.communications_inbound_open",
                json!({}),
            )
            .await
        {
            tracing::error!(target: "gobby.lifecycle", generation, error = %describe(&error), "worker communications inbound activation failed");
        }
    }

    /// Logs a failed slot of spawn `n` and records it as passed and failed.
    fn fail_slot(&self, n: u64, slot: RecoverySlot, reason: &str) {
        tracing::warn!(
            target: "gobby.lifecycle",
            "recovery step {} failed: {reason}",
            slot.name()
        );
        self.progress.fail(n, slot);
    }

    /// Fails `slot` in the running order and adds it to the order's failed slots.
    fn fail(&self, order: &mut OrderState, slot: RecoverySlot, reason: &str) {
        self.fail_slot(order.n, slot, reason);
        if !order.failed.contains(&slot) {
            order.failed.push(slot);
        }
    }

    /// The drain slot: its fields are kept for the classification.
    async fn drain_slot<C: WorkerChannel>(
        &self,
        entry: &SlotSpec,
        channel: &mut C,
        session: &mut WorkerSession,
        order: &mut OrderState,
    ) -> Result<(), WorkerStartError> {
        let slot = entry.slot;
        let params = json!({ "restart_horizon_ms": order.horizon });
        match self
            .run_slot(entry, channel, session, order.input(), params)
            .await?
        {
            Ran::Native(StepOutput::Drain(drain)) => {
                order.drain = Some(drain);
                self.progress.succeed(order.n, slot);
            }
            Ran::Python(value) => {
                let op = entry.python_op.unwrap_or(slot.name());
                let drain = decode_drain(&value).map_err(|violation| undecodable(op, violation))?;
                order.drain = Some(drain);
                self.progress.succeed(order.n, slot);
            }
            Ran::Native(_) => self.fail(order, slot, WRONG_OUTPUT),
            Ran::Failed(reason) => self.fail(order, slot, &reason),
            Ran::Skipped => self.progress.publish(order.n, slot),
        }
        Ok(())
    }

    /// The classification slot: it runs only on the drain's fields, and its processing sets
    /// the carry and the barrier's degraded mark.
    async fn classification_slot<C: WorkerChannel>(
        &self,
        entry: &SlotSpec,
        channel: &mut C,
        session: &mut WorkerSession,
        order: &mut OrderState,
    ) -> Result<(), WorkerStartError> {
        let slot = entry.slot;
        let ran = match order.drain.as_ref() {
            Some(drain) => {
                let params = classification_params(drain);
                self.run_slot(entry, channel, session, order.input(), params)
                    .await?
            }
            None => Ran::Skipped,
        };
        let carry = match ran {
            Ran::Native(StepOutput::Outcome(outcome)) => Some(Carry::returned(outcome)),
            Ran::Python(value) => {
                let op = entry.python_op.unwrap_or(slot.name());
                let outcome =
                    decode_outcome(&value).map_err(|violation| undecodable(op, violation))?;
                Some(Carry::returned(outcome))
            }
            Ran::Native(_) => {
                self.fail(order, slot, WRONG_OUTPUT);
                None
            }
            Ran::Failed(reason) => {
                self.fail(order, slot, &reason);
                None
            }
            Ran::Skipped => {
                self.progress.publish(order.n, slot);
                None
            }
        };
        let carry = match carry {
            Some(carry) if carry.complete => {
                self.progress.succeed(order.n, slot);
                carry
            }
            Some(carry) => {
                self.fail(
                    order,
                    slot,
                    "the hook replay barrier is incomplete: an unresolved lookup failed",
                );
                carry
            }
            None => Carry::failed(),
        };
        if carry.complete {
            self.ctx.degraded().clear(BARRIER_DEGRADED);
        } else {
            self.ctx.degraded().mark(BARRIER_DEGRADED);
        }
        if let Some(writer) = &self.admission {
            let cause = (!carry.complete).then_some(if order.drain.is_some() {
                slot
            } else {
                RecoverySlot::HookInboxDrain
            });
            writer.carry_set(order.n, carry.complete, cause);
        }
        order.carry = Some(carry);
        Ok(())
    }

    /// Why the cron slot is withheld in this order: an incomplete barrier, or an agent run
    /// reconciliation that did not succeed in this spawn. `None` when the op may run.
    fn cron_withheld(&self, order: &OrderState) -> Option<&'static str> {
        if !order.barrier_complete() {
            return Some("the hook replay barrier is incomplete");
        }
        let reached = self.progress.current();
        let reconciled = reached.spawn == order.n
            && reached
                .succeeded
                .contains(&RecoverySlot::AgentRunReconciliation);
        (!reconciled).then_some("the agent run reconciliation did not succeed")
    }

    /// The cron slot: withheld with no call unless the barrier is complete and the agent run
    /// reconciliation succeeded; otherwise its native step, or the cron startup reconcile op
    /// with no params. A reply that does not decode fails the slot and replaces the worker,
    /// because the op committed effects the driver cannot read.
    async fn cron_slot<C: WorkerChannel>(
        &self,
        entry: &SlotSpec,
        channel: &mut C,
        session: &mut WorkerSession,
        order: &mut OrderState,
    ) -> Result<(), WorkerStartError> {
        let slot = entry.slot;
        if let Some(reason) = self.cron_withheld(order) {
            tracing::warn!(
                target: "gobby.lifecycle",
                "recovery step {} withheld: {reason}",
                slot.name()
            );
            self.progress.publish(order.n, slot);
            return Ok(());
        }
        let entry = SlotSpec {
            python_op: Some(CRON_RECONCILE_OP),
            ..*entry
        };
        match self
            .run_slot(&entry, channel, session, order.input(), json!({}))
            .await?
        {
            Ran::Native(StepOutput::Done) => self.progress.succeed(order.n, slot),
            Ran::Python(value) => match decode_cron_output(&value) {
                Ok(output) => {
                    for held in &output.held {
                        tracing::warn!(
                            target: "gobby.lifecycle",
                            "cron run {} held: {} (candidates {:?})",
                            held.cron_run_id,
                            held.reason,
                            held.candidates
                        );
                    }
                    let lines = output.held.iter().map(HeldRun::status_line).collect();
                    self.record_held(order.n, slot, lines);
                    self.progress.succeed(order.n, slot);
                }
                Err(violation) => {
                    self.fail(order, slot, CRON_RECONCILE_MALFORMED);
                    return Err(undecodable(CRON_RECONCILE_OP, violation));
                }
            },
            Ran::Native(_) => self.fail(order, slot, WRONG_OUTPUT),
            Ran::Failed(reason) => self.fail(order, slot, &reason),
            Ran::Skipped => self.progress.publish(order.n, slot),
        }
        Ok(())
    }

    /// The readiness slot: the row is marked ready only when the op set the flag and no slot
    /// of this attempt failed.
    async fn ready_slot<C: WorkerChannel>(
        &self,
        entry: &SlotSpec,
        channel: &mut C,
        session: &mut WorkerSession,
        order: &mut OrderState,
        row: &dyn RecoveryRow,
    ) -> Result<(), WorkerStartError> {
        let slot = entry.slot;
        let failed_steps: Vec<&'static str> =
            order.failed.iter().map(|failed| failed.name()).collect();
        let params = json!({ "failed_steps": failed_steps });
        match self
            .run_slot(entry, channel, session, order.input(), params)
            .await?
        {
            Ran::Python(value) => {
                let op = entry.python_op.unwrap_or(slot.name());
                let marked =
                    decode_ready(&value).map_err(|violation| undecodable(op, violation))?;
                if marked && order.failed.is_empty() {
                    row.ready();
                    self.progress.succeed(order.n, slot);
                    self.complete_recovery(slot).await?;
                } else {
                    self.progress.publish(order.n, slot);
                }
            }
            // A native readiness step reports no flag, so the row is not marked ready.
            Ran::Native(StepOutput::Done) | Ran::Skipped => self.progress.publish(order.n, slot),
            Ran::Native(_) => self.fail(order, slot, WRONG_OUTPUT),
            Ran::Failed(reason) => self.fail(order, slot, &reason),
        }
        Ok(())
    }

    /// Runs each family's recovery completion on the first order of the lease lifetime that
    /// marked the row ready. A fatal error is returned for the supervisor to act on, and the
    /// completion is then still owed.
    async fn complete_recovery(&self, slot: RecoverySlot) -> Result<(), WorkerStartError> {
        if self.completion_sent.load(Ordering::SeqCst) {
            return Ok(());
        }
        run_recovery_complete(&self.entries, &self.ctx)
            .await
            .map_err(|failure| WorkerStartError::Recovery {
                step: slot.name(),
                cause: RecoveryFailure::Fatal(failure),
            })?;
        self.completion_sent.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Runs `entry`'s native registration, or else its Python op with `params`.
    async fn run_slot<C: WorkerChannel>(
        &self,
        entry: &SlotSpec,
        channel: &mut C,
        session: &mut WorkerSession,
        input: StepInput<'_>,
        params: Value,
    ) -> Result<Ran, WorkerStartError> {
        let slot = entry.slot;
        if let Some(registration) = self.native.iter().find(|native| native.slot == slot) {
            return match registration.step.run(&self.ctx, input).await {
                Ok(output) => Ok(Ran::Native(output)),
                Err(HookError::Ordinary { message }) => {
                    self.ctx.degraded().mark(registration.family);
                    Ok(Ran::Failed(message))
                }
                Err(HookError::Fatal {
                    message,
                    relaunch_could_clear,
                }) => Err(WorkerStartError::Recovery {
                    step: slot.name(),
                    cause: RecoveryFailure::Fatal(StartFailure {
                        family: registration.family,
                        message,
                        relaunch_could_clear,
                    }),
                }),
            };
        }
        let Some(op) = entry.python_op else {
            return Ok(if has_no_work(slot) {
                Ran::Native(StepOutput::Done)
            } else {
                Ran::Skipped
            });
        };
        match perform_recovery_invoke(channel, session, op, params).await {
            Ok(value) => Ok(Ran::Python(value)),
            Err(error) => match classify(&error) {
                CallClass::SlotFailed => Ok(Ran::Failed(describe(&error))),
                CallClass::Crash => Err(crash(op_step(op), error)),
            },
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
