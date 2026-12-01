//! The cron slot: withheld until the barrier is complete and this spawn's agent run
//! reconciliation succeeded, then the cron startup reconcile, whose held runs the driver keeps
//! for the periodic groups' statuses.

use gobby_core::recovery_step::{RecoverySlot, StepOutput};
use serde_json::json;

use super::{OrderState, Ran, RecoveryDriver, WRONG_OUTPUT, undecodable};
use crate::lifecycle::recovery::SlotSpec;
use crate::lifecycle::recovery::cron::{
    CRON_RECONCILE_MALFORMED, CRON_RECONCILE_OP, HeldRun, decode_cron_output,
};
use crate::lifecycle::worker_handshake::{WorkerChannel, WorkerSession};
use crate::lifecycle::worker_phases::WorkerStartError;

impl RecoveryDriver {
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
    pub(super) async fn cron_slot<C: WorkerChannel>(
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
}
