//! The hook replay barrier's slots: the drain, whose fields feed the classification, and the
//! classification, whose outcome becomes the order's carry and sets the barrier's degraded
//! mark and the admission's carry. The periodic pass over fenced runs reruns both.

use gobby_core::family::lifecycle::HookError;
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::recovery_step::{
    BarrierProvenance, RecoverySlot, StepInput, StepOutput, barrier_complete,
};
use serde_json::json;

use super::{BARRIER_DEGRADED, Carry, OrderState, Ran, RecoveryDriver, WRONG_OUTPUT, undecodable};
use crate::lifecycle::ownership::OwnerSelection;
use crate::lifecycle::recovery::SlotSpec;
use crate::lifecycle::recovery::carry::{classification_params, decode_drain, decode_outcome};
use crate::lifecycle::worker_handshake::{
    ProtocolViolation, WorkerCallError, WorkerChannel, WorkerSession, perform_recovery_invoke,
};
use crate::lifecycle::worker_phases::WorkerStartError;
use crate::wake_host::NativeAttentionHost;

impl RecoveryDriver {
    pub(crate) fn owns_native_agent_reconciliation(&self) -> bool {
        matches!(
            self.owner_for(RecoverySlot::AgentRunReconciliation),
            OwnerSelection::Native(_)
        )
    }

    /// Recheck precisely the local runs captured before the native hook barrier.
    pub(crate) async fn reclassify_native_fenced_runs(&self) -> Result<u64, HookError> {
        let unavailable = || HookError::Ordinary {
            message: "Native agent reclassification is missing its recovery bindings".to_owned(),
        };
        let failed = || HookError::Ordinary {
            message: "Native agent reclassification could not finish".to_owned(),
        };
        let (Some(pool), Some(host), Some(drain), Some(classify)) = (
            self.ctx.serve_pool(),
            self.ctx.extension::<NativeAttentionHost>(),
            self.registration_for(RecoverySlot::HookInboxDrain),
            self.registration_for(RecoverySlot::HookBarrierClassification),
        ) else {
            return Err(unavailable());
        };
        let fence = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
        fence
            .clone()
            .scope(async {
                fence
                    .with_current_binding(&pool, || ())
                    .map_err(|_| failed())?;
                // Before the early return: a dead host's terminals need no fenced run.
                if let Err(error) = host.settle_orphans().await {
                    tracing::warn!(target: "gobby.daemon", "terminals of dead hosts are not settled: {error:#}");
                }
                let selected = host.fenced_restart_runs().await.map_err(|_| failed())?;
                if selected.is_empty() {
                    return Ok(0);
                }
                let input = StepInput {
                    spawn: self.round().kind,
                    restart_horizon_ms: self.current_horizon(),
                    drain: None,
                    outcome: None,
                    barrier: None,
                    barrier_complete: None,
                };
                let StepOutput::Drain(drained) = drain.step.run(&self.ctx, input).await? else {
                    return Err(failed());
                };
                fence
                    .with_current_binding(&pool, || ())
                    .map_err(|_| failed())?;
                let StepOutput::Outcome(outcome) = classify
                    .step
                    .run(
                        &self.ctx,
                        StepInput {
                            drain: Some(&drained),
                            ..input
                        },
                    )
                    .await?
                else {
                    return Err(failed());
                };
                if !outcome.settled || !barrier_complete(BarrierProvenance::Succeeded, &outcome) {
                    return Ok(0);
                }
                let excluded = outcome
                    .queued_run_ids
                    .iter()
                    .filter_map(|id| id.parse().ok())
                    .collect::<Vec<_>>();
                host.reconcile_restart_runs(Some(&selected), &excluded)
                    .await
                    .map_err(|_| failed())
            })
            .await
    }

    /// The drain slot: its fields are kept for the classification.
    pub(super) async fn drain_slot<C: WorkerChannel>(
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
                self.record_slot_success(order.n, slot, session);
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
    pub(super) async fn classification_slot<C: WorkerChannel>(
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
                self.record_slot_success(order.n, slot, session);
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
}

/// Runs one periodic reconciliation pass over the worker's fenced runs.
pub async fn reclassify_fenced_runs<C: WorkerChannel>(
    driver: &RecoveryDriver,
    channel: &mut C,
    session: &mut WorkerSession,
) -> Result<u64, WorkerCallError> {
    // This worker-only pass has no proof for a transferred slot.
    if [
        RecoverySlot::HookInboxDrain,
        RecoverySlot::HookBarrierClassification,
        RecoverySlot::AgentRunReconciliation,
    ]
    .into_iter()
    .any(|slot| matches!(driver.owner_for(slot), OwnerSelection::Native(_)))
    {
        return Ok(0);
    }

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
