//! The cron slot: withheld until the barrier is complete and this spawn's agent run
//! reconciliation succeeded, then the cron startup reconcile, whose held runs the driver keeps
//! for the periodic groups' statuses.

use std::sync::{Arc, OnceLock, PoisonError, Weak};

use gobby_core::domain_error::{DomainError, DomainErrorClass as Class};
use gobby_core::recovery_step::{RecoverySlot, StepOutput};
use gobby_core::route_family::RouteFamily;
use gobby_cron::family::ManualService;
use gobby_cron::protection::ProtectedService;
use gobby_cron::scheduler::RecoveryReport;
use serde_json::json;

use super::{OrderState, Ran, RecoveryDriver, WRONG_OUTPUT, undecodable};
use crate::admin_lifecycle::bindings::RUNS_WAIT;
use crate::cron_runtime::CronLease;
use crate::lifecycle::ownership::{OwnerKey, OwnerSelection};
use crate::lifecycle::recovery::SlotSpec;
use crate::lifecycle::recovery::cron::{
    CRON_RECONCILE_MALFORMED, CRON_RECONCILE_OP, HeldRun, decode_cron_output,
};
use crate::lifecycle::worker_handshake::{WorkerChannel, WorkerSession};
use crate::lifecycle::worker_phases::WorkerStartError;

impl RecoveryDriver {
    /// Build the in-process query for the native protected GET and R6 stop guard.
    pub fn cron_protected_service(owner: Arc<OnceLock<Weak<Self>>>) -> ProtectedService {
        ProtectedService(Arc::new(move || {
            let owner = Arc::clone(&owner);
            Box::pin(async move {
                let unavailable =
                    || DomainError::new(Class::Unavailable, "Cron scheduler is not available");
                let driver = owner
                    .get()
                    .and_then(Weak::upgrade)
                    .ok_or_else(unavailable)?;
                let lease = driver.cron_lease().ok_or_else(unavailable)?;
                let runs = tokio::time::timeout(RUNS_WAIT, lease.protected_runs())
                    .await
                    .map_err(|_| unavailable())??;
                if !driver
                    .cron_lease()
                    .is_some_and(|current| Arc::ptr_eq(&lease, &current))
                {
                    return Err(unavailable());
                }
                Ok(runs)
            })
        }))
    }

    pub(crate) fn cron_manual_service(owner: Arc<OnceLock<Weak<Self>>>) -> ManualService {
        ManualService(Arc::new(move |project, job| {
            let owner = Arc::clone(&owner);
            Box::pin(async move {
                let lease = owner
                    .get()
                    .and_then(Weak::upgrade)
                    .and_then(|driver| driver.cron_lease())
                    .ok_or_else(|| {
                        DomainError::new(Class::Unavailable, "Cron scheduler is not available")
                    })?;
                lease.manual(project, job).await
            })
        }))
    }

    pub(crate) fn set_cron_lease(&self, lease: Option<Arc<CronLease>>) {
        *self
            .cron_lease
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = lease;
    }

    fn cron_lease(&self) -> Option<Arc<CronLease>> {
        self.cron_lease
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn native_cron_selected(&self) -> bool {
        matches!(self.owner_for(RecoverySlot::CronScheduler), OwnerSelection::Native(family)
            if family == RouteFamily::<()>::name(&gobby_cron::family::CRON))
    }

    pub(super) fn selected_native_cron_lease(&self) -> Option<Arc<CronLease>> {
        self.native_cron_selected()
            .then(|| self.cron_lease())
            .flatten()
    }

    pub(super) fn record_bound_cron(&self, order: &OrderState, report: RecoveryReport) {
        self.record_cron_held(
            order,
            RecoverySlot::CronScheduler,
            report.held.into_iter().map(|held| HeldRun {
                cron_run_id: held.run_id.to_string(),
                reason: held.reason,
                candidates: held
                    .candidates
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect(),
            }),
        );
    }

    fn record_cron_held(
        &self,
        order: &OrderState,
        slot: RecoverySlot,
        holds: impl IntoIterator<Item = HeldRun>,
    ) {
        let lines = holds
            .into_iter()
            .map(|held| {
                tracing::warn!(
                    target: "gobby.lifecycle",
                    "cron run {} held: {} (candidates {:?})",
                    held.cron_run_id, held.reason, held.candidates
                );
                held.status_line()
            })
            .collect();
        self.record_held(order.n, slot, lines);
    }

    /// Why the cron slot is withheld in this order: an incomplete barrier, or an agent run
    /// reconciliation that did not succeed in this spawn. `None` when the op may run.
    pub(super) fn cron_withheld(&self, order: &OrderState) -> Option<&'static str> {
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
        let owner = self.owner_for(slot);
        let native_cron = self.native_cron_selected();
        if (matches!(owner, OwnerSelection::Legacy) || native_cron)
            && let Some(lease) = self.cron_lease()
        {
            let handlers_proven = self.owners().is_none_or(|owners| {
                owners.cron_handlers_proven(session.generation(), session.owner_proof())
            });
            if !handlers_proven || !self.proved_startup_skips(slot, session) {
                self.fail(order, slot, super::UNPROVEN_OWNER_SKIP);
                return Ok(());
            }
            match lease.recover().await {
                Ok(report) => {
                    self.record_bound_cron(order, report);
                    if native_cron {
                        session.record_owner_skip(OwnerKey::Recovery(slot));
                    }
                    self.progress.succeed(order.n, slot);
                }
                Err(error) => self.fail(order, slot, &error.to_string()),
            }
            return Ok(());
        }
        if native_cron {
            self.fail(order, slot, "native_cron_binding_unavailable");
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
            Ran::Native(StepOutput::Done) => {
                if matches!(self.owner_for(slot), OwnerSelection::Native(_)) {
                    session.record_owner_skip(OwnerKey::Recovery(slot));
                }
                self.progress.succeed(order.n, slot);
            }
            Ran::Python(value) => match decode_cron_output(&value) {
                Ok(output) => {
                    self.record_cron_held(order, slot, output.held);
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
