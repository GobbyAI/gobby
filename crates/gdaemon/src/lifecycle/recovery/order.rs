//! Runs the pre-spawn and worker recovery passes, carrying outcomes across the order.
//!
//! Each slot is isolated: a failed slot is logged and recorded, and every later slot still
//! runs. The drain's and the classification's results are carried to the later slots, with
//! the barrier's provenance and its one completeness value. A crash-class call error or a
//! native fatal error ends the order at once; an incomplete barrier ends the attempt only
//! after every slot was processed.

use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::bootstrap::RunMode;
use gobby_core::family::lifecycle::{
    HookError, SpawnKind, StartFailure, run_before_spawn, run_recovery_complete,
};
use gobby_core::recovery_step::{
    BarrierOutcome, BarrierProvenance, DrainFields, RecoverySlot, StepInput, StepOutput,
    barrier_complete,
};
use gobby_core::startup_step::StepOutcome;
use serde_json::{Value, json};

use super::{OrderReport, RecoveryDriver, RecoveryRow, Round};
use crate::front_door::worker_admission::AdmissionState;
use crate::lifecycle::recovery::SlotSpec;
use crate::lifecycle::recovery::carry::{
    CallClass, StepRecords, agent_run_params, barrier_complete_params, classification_params,
    classify, decode_drain, decode_outcome, decode_ready, decode_records, hold_params,
    queued_hold_params, session_params,
};
use crate::lifecycle::worker_handshake::{
    ProtocolViolation, WorkerCallError, WorkerChannel, WorkerSession, perform_recovery_invoke,
};
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError};
use crate::startup::progress::{PUBLIC_STEP_NAMES, UNNAMED_STEP};

/// The degraded-set name an incomplete barrier marks, until a complete barrier clears it.
const BARRIER_DEGRADED: &str = "hook_replay_barrier";
/// The prefix every recovery op name carries.
const OP_PREFIX: &str = "recovery.";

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
        if let Some(fence) = channel.start_fence() {
            return Err(WorkerStartError::from_fence("recovery_order", fence));
        }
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
                }
                RecoverySlot::RecoveryReady => {
                    self.ready_slot(entry, channel, session, &mut order, row)
                        .await?;
                }
                _ if self.already_done(slot) => {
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
                        }
                        Ran::Python(value) => {
                            if reports_records(slot) {
                                let op = entry.python_op.unwrap_or(slot.name());
                                let records = decode_records(&value)
                                    .map_err(|violation| undecodable(op, violation))?;
                                record_on_row(row, &records);
                            }
                            self.succeed_slot(order.n, slot, channel, session).await?;
                        }
                        Ran::Native(_) => self.fail(&mut order, slot, WRONG_OUTPUT),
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
            let outcome = registration.step.run(&self.ctx, input).await;
            if let Some(fence) = channel.start_fence() {
                return Err(WorkerStartError::from_fence(slot.name(), fence));
            }
            return match outcome {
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
                CallClass::Crash | CallClass::Fenced => Err(crash(op_step(op), error)),
            },
        }
    }
}
