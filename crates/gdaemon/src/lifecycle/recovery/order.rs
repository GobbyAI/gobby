//! Runs the pre-spawn and worker recovery passes, carrying outcomes across the order.
//!
//! Each slot is isolated: a failed slot is logged and recorded, and every later slot still
//! runs. The drain's and the classification's results are carried to the later slots, with
//! the barrier's provenance and its one completeness value. A crash-class call error or a
//! native fatal error ends the order at once; an incomplete barrier ends the attempt only
//! after every slot was processed.
//!
//! The barrier's two slots live in `barrier`, and the cron slot in `cron_slot`.

#[path = "driver/barrier.rs"]
mod barrier;
#[path = "driver/cron_slot.rs"]
mod cron_slot;

#[path = "driver/no_worker.rs"]
mod no_worker;

pub use barrier::reclassify_fenced_runs;

use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::bootstrap::RunMode;
use gobby_core::family::lifecycle::{
    SpawnKind, StartFailure, run_before_spawn, run_recovery_complete,
};
use gobby_core::recovery_step::{
    BarrierOutcome, BarrierProvenance, DrainFields, RecoverySlot, StepInput, StepOutput,
    barrier_complete,
};
use gobby_core::startup_step::StepOutcome;
use serde_json::{Value, json};

use super::{OrderReport, RecoveryDriver, RecoveryRow, Round};
use crate::front_door::worker_admission::AdmissionState;
use crate::lifecycle::ownership::{OwnerKey, OwnerSelection};
use crate::lifecycle::recovery::SlotSpec;
use crate::lifecycle::recovery::carry::{
    CallClass, StepRecords, agent_run_params, barrier_complete_params, classify, decode_ready,
    decode_records, hold_params, queued_hold_params, session_params,
};
use crate::lifecycle::services::record_reported_errors;
use crate::lifecycle::worker_handshake::{
    ProtocolViolation, WorkerCallError, WorkerChannel, WorkerSession, perform_recovery_invoke,
};
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError};
use crate::startup::progress::{PUBLIC_STEP_NAMES, UNNAMED_STEP};
use crate::wake_host::NativeAttentionHost;

/// The degraded-set name an incomplete barrier marks, until a complete barrier clears it.
const BARRIER_DEGRADED: &str = "hook_replay_barrier";
/// The prefix every recovery op name carries.
const OP_PREFIX: &str = "recovery.";
const UNPROVEN_OWNER_SKIP: &str = "native owner skip was not proven in this worker attempt";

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

/// Holds the sessions of the runs a complete barrier left queued, before any slot that wakes
/// (D-R3-24). An incomplete barrier leaves the earlier hold in place.
fn hold_queued_sessions(host: Option<&NativeAttentionHost>, carry: Option<&Carry>) {
    if let (Some(host), Some(carry)) = (host, carry)
        && carry.complete
    {
        host.hold_turn_end_idle(carry.outcome.queued_session_ids.iter().cloned().collect());
    }
}

/// Arms the wake host's restart policy after the restart step of round `order.n` succeeded,
/// with the horizon and exclusions that step was sent, when its barrier was complete and its
/// outcome safe. Any other slot or outcome leaves the policy as the round's start left it.
async fn arm_restart_policy(
    host: Option<&NativeAttentionHost>,
    order: &OrderState,
    slot: RecoverySlot,
) {
    let (Some(host), RecoverySlot::RestartSessionReconciliation, Some(carry)) =
        (host, slot, order.carry.as_ref())
    else {
        return;
    };
    if !(carry.complete && carry.outcome.session_recovery_safe) {
        return;
    }
    let excluded = carry.outcome.excluded_session_ids.iter().cloned().collect();
    host.restart_policy()
        .arm(order.n, order.horizon, excluded)
        .await;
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
    WorkerStartError::from_exchange(step, error, |error| WorkerStartError::Recovery {
        step,
        cause: RecoveryFailure::Call(error),
    })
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
const MISSING_NATIVE_OWNER: &str = "native owner has no matching recovery registration";
impl RecoveryDriver {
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
            let Some(registration) = self.registration_for(slot) else {
                if matches!(self.owner_for(slot), OwnerSelection::Native(_)) {
                    self.fail_slot(round.n, slot, MISSING_NATIVE_OWNER);
                } else {
                    self.progress.publish(round.n, slot);
                }
                continue;
            };
            // The supervisor reaches this pass only with no live predecessor. The immutable
            // owner decision also reserves any lifespan exclusion for this worker attempt.
            if self.owners().is_some_and(|owners| {
                owners
                    .native_cohort(OwnerKey::Recovery(slot))
                    .iter()
                    .any(|key| matches!(key, OwnerKey::Start(_) | OwnerKey::CronHandler(_)))
            }) {
                self.fail_slot(round.n, slot, UNPROVEN_OWNER_SKIP);
                continue;
            }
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
                Err(error) => match error.into_ordinary(registration.family) {
                    Ok(message) => {
                        self.ctx.degraded().mark(registration.family);
                        self.fail_slot(round.n, slot, &message);
                    }
                    Err(failure) => {
                        self.fail_slot(round.n, slot, &failure.message);
                        return Err(failure);
                    }
                },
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
        if let Some(fence) = channel.start_fence() {
            return Err(WorkerStartError::from_fence("recovery_order", fence));
        }
        row.pending();
        self.progress.begin_spawn(round.n);
        let reached = self.progress.current();
        let failed = if reached.spawn == round.n {
            for &slot in &reached.succeeded {
                if slot.pre_spawn()
                    && matches!(self.owner_for(slot), OwnerSelection::Native(_))
                    && self.proved_startup_skips(slot, session)
                {
                    session.record_owner_skip(OwnerKey::Recovery(slot));
                }
            }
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
        let wake_host = self.ctx.extension::<NativeAttentionHost>();
        if let Some(replay) = self.ctx.extension::<crate::wake_host::replay::WakeReplay>()
            && let Err(error) = replay.pause().await
        {
            tracing::warn!(target: "gobby.lifecycle", %error, "wake replay did not settle before recovery");
        }
        if let Some(host) = &wake_host {
            host.restart_policy().begin_round(order.n).await;
        }
        for entry in self.order {
            let slot = entry.slot;
            if let Some(fence) = channel.start_fence() {
                return Err(WorkerStartError::from_fence(slot.name(), fence));
            }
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
                    hold_queued_sessions(wake_host.as_deref(), order.carry.as_ref());
                }
                RecoverySlot::CronScheduler => {
                    self.cron_slot(entry, channel, session, &mut order).await?;
                }
                RecoverySlot::RecoveryReady => {
                    self.ready_slot(entry, channel, session, &mut order, row)
                        .await?;
                }
                _ if self.already_done(slot) && self.proved_startup_skips(slot, session) => {
                    self.succeed_slot(order.n, slot, channel, session).await?;
                }
                _ => {
                    let params = order.carried_params(slot);
                    let ran = self
                        .run_slot(entry, channel, session, order.input(), params)
                        .await?;
                    match ran {
                        Ran::Native(StepOutput::Done) => {
                            self.remember(slot);
                            self.succeed_slot(order.n, slot, channel, session).await?;
                            arm_restart_policy(wake_host.as_deref(), &order, slot).await;
                        }
                        Ran::Python(value) => {
                            if reports_records(slot) {
                                let op = entry.python_op.unwrap_or(slot.name());
                                let records = decode_records(&value)
                                    .map_err(|violation| undecodable(op, violation))?;
                                record_on_row(row, &records);
                            } else if slot == RecoverySlot::CommunicationsStart {
                                // A failed start returns normally with its id; an older
                                // worker's null reply names none.
                                record_reported_errors(&value, row);
                            }
                            self.succeed_slot(order.n, slot, channel, session).await?;
                            arm_restart_policy(wake_host.as_deref(), &order, slot).await;
                        }
                        Ran::Native(_) => self.fail(&mut order, slot, WRONG_OUTPUT),
                        // As in Python, a Dream reconcile that ran and failed degrades memory
                        // and the start still becomes ready. An unproven owner still blocks.
                        Ran::Failed(reason)
                            if slot == RecoverySlot::MemoryDreamReconcile
                                && self.registration_for(slot).is_some()
                                && self.proved_startup_skips(slot, session) =>
                        {
                            self.fail_slot(order.n, slot, &reason);
                        }
                        Ran::Failed(reason) => self.fail(&mut order, slot, &reason),
                        Ran::Skipped => self.progress.publish(order.n, slot),
                    }
                }
            }
        }
        if let Some(fence) = channel.start_fence() {
            return Err(WorkerStartError::from_fence("recovery_order", fence));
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

    fn record_slot_success(
        &self,
        generation: u64,
        slot: RecoverySlot,
        session: &mut WorkerSession,
    ) {
        if matches!(self.owner_for(slot), OwnerSelection::Native(_)) {
            session.record_owner_skip(OwnerKey::Recovery(slot));
        }
        self.progress.succeed(generation, slot);
    }

    async fn succeed_slot<C: WorkerChannel>(
        &self,
        generation: u64,
        slot: RecoverySlot,
        channel: &mut C,
        session: &mut WorkerSession,
    ) -> Result<(), WorkerStartError> {
        if let Some(fence) = channel.start_fence() {
            return Err(WorkerStartError::from_fence(slot.name(), fence));
        }
        self.record_slot_success(generation, slot, session);
        let first_hold_succeeded = self
            .admission
            .as_ref()
            .is_some_and(|writer| writer.slot_ok(generation, slot));
        if first_hold_succeeded
            && self.mode != RunMode::Node
            && let Err(error) = perform_recovery_invoke(
                channel,
                session,
                "services.communications_inbound_open",
                json!({}),
            )
            .await
        {
            if let WorkerCallError::Fenced(fence) = error {
                return Err(WorkerStartError::from_fence(slot.name(), fence));
            }
            tracing::error!(target: "gobby.lifecycle", generation, error = %describe(&error), "worker communications inbound activation failed");
        }
        Ok(())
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
        let failed_steps =
            self.monitor_readiness
                .failed_steps(&order.failed, self.succeeded(), self.mode);
        let params = json!({ "failed_steps": failed_steps });
        match self
            .run_slot(entry, channel, session, order.input(), params)
            .await?
        {
            Ran::Python(value) => {
                let op = entry.python_op.unwrap_or(slot.name());
                let marked =
                    decode_ready(&value).map_err(|violation| undecodable(op, violation))?;
                if marked && failed_steps.is_empty() {
                    row.ready();
                    self.progress.succeed(order.n, slot);
                    self.complete_recovery(slot, session).await?;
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

    /// Completes each family's hook once per lease, when recovery is ready and the current
    /// session proves its startup omissions. A fatal error leaves that hook pending.
    async fn complete_recovery(
        &self,
        slot: RecoverySlot,
        session: &WorkerSession,
    ) -> Result<(), WorkerStartError> {
        let mut entries: Vec<_> = {
            let completed = self
                .completed_entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.entries
                .iter()
                .copied()
                .enumerate()
                .filter(|(index, entry)| {
                    !completed.contains(index) && self.startup_entry_proven(entry, session)
                })
                .collect()
        };
        // Match the lifecycle pass's rank order and preserve registry order for ties.
        entries.sort_by_key(|(_, entry)| entry.family.start_rank());
        for (index, entry) in entries {
            run_recovery_complete(std::slice::from_ref(&entry), &self.ctx)
                .await
                .map_err(|failure| WorkerStartError::Recovery {
                    step: slot.name(),
                    cause: RecoveryFailure::Fatal(failure),
                })?;
            self.completed_entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(index);
        }
        Ok(())
    }

    fn proved_startup_skips(&self, slot: RecoverySlot, session: &WorkerSession) -> bool {
        self.owners().is_none_or(|owners| {
            owners
                .native_cohort(OwnerKey::Recovery(slot))
                .iter()
                .copied()
                .filter(|key| {
                    matches!(
                        key,
                        OwnerKey::Start(_) | OwnerKey::Lifespan(_) | OwnerKey::CronHandler(_)
                    )
                })
                .all(|key| session.proved_owner_skip(key))
        })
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
        if let Some(registration) = self.registration_for(slot) {
            if !self.proved_startup_skips(slot, session) {
                return Ok(Ran::Failed(UNPROVEN_OWNER_SKIP.into()));
            }
            let outcome = registration.step.run(&self.ctx, input).await;
            if let Some(fence) = channel.start_fence() {
                return Err(WorkerStartError::from_fence(slot.name(), fence));
            }
            return match outcome {
                Ok(output) => Ok(Ran::Native(output)),
                Err(error) => match error.into_ordinary(registration.family) {
                    Ok(message) => {
                        self.ctx.degraded().mark(registration.family);
                        Ok(Ran::Failed(message))
                    }
                    Err(failure) => Err(WorkerStartError::Recovery {
                        step: slot.name(),
                        cause: RecoveryFailure::Fatal(failure),
                    }),
                },
            };
        }
        if matches!(self.owner_for(slot), OwnerSelection::Native(_)) {
            return Ok(Ran::Failed(MISSING_NATIVE_OWNER.into()));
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
                CallClass::Crash | CallClass::Fenced => Err(crash(op_step(op), error)),
            },
        }
    }
}
