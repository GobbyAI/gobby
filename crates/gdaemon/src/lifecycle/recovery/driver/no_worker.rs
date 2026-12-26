use super::*;
use crate::lifecycle::recovery::driver::{HorizonRule, NoWorkerRecoveryOutcome};
use gobby_core::bootstrap::RouteBackend;

impl RecoveryDriver {
    /// Runs the native slots for a generation allocated by the supervisor.
    pub(crate) async fn run_native_round(
        &self,
        row: &dyn RecoveryRow,
        generation: u64,
        lease_epoch: Option<i64>,
        lease_and_stop_current: impl Fn() -> bool,
    ) -> Result<Option<NoWorkerRecoveryOutcome>, StartFailure> {
        if !lease_and_stop_current() {
            return Ok(None);
        }
        let first = self.round().n == 0 && !self.lifetime_released.load(Ordering::SeqCst);
        let round = Round {
            n: generation,
            kind: if first {
                SpawnKind::FirstStart
            } else {
                SpawnKind::Respawn
            },
            horizon: if first {
                HorizonRule::Bind(self.start_horizon_ms)
            } else {
                HorizonRule::PhaseEnd
            },
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let horizon = round
            .horizon
            .resolve(i64::try_from(now.as_millis()).unwrap_or(i64::MAX));
        self.progress.begin_attempt(generation);
        self.current_horizon.store(horizon, Ordering::SeqCst);
        *self.round.lock().unwrap_or_else(PoisonError::into_inner) = round;
        row.pending();

        let current = || lease_and_stop_current() && self.progress.current().spawn == generation;
        let mut order = OrderState {
            n: generation,
            kind: round.kind,
            horizon,
            failed: Vec::new(),
            drain: None,
            carry: None,
        };
        let mut retryable = false;
        let wake_host = self.ctx.extension::<NativeAttentionHost>();
        if let Some(host) = &wake_host {
            host.restart_policy().begin_round(generation).await;
        }
        for entry in self.order {
            if !current() {
                return Ok(None);
            }
            let slot = entry.slot;
            if self.mode_skips(entry) || slot == RecoverySlot::RecoveryReady {
                self.progress.publish(generation, slot);
                continue;
            }
            let owner = self.owner_for(slot);
            if slot == RecoverySlot::CronScheduler {
                if !matches!(owner, OwnerSelection::Native(_))
                    || self.cron_withheld(&order).is_some()
                {
                    self.progress.publish(generation, slot);
                    continue;
                }
                if let Some(lease) = self.selected_native_cron_lease() {
                    let result = lease.recover().await;
                    if !current() {
                        return Ok(None);
                    }
                    match result {
                        Ok(report) => {
                            self.record_bound_cron(&order, report);
                            self.progress.succeed(generation, slot);
                        }
                        Err(error) => self.fail(&mut order, slot, &error.to_string()),
                    }
                    continue;
                }
            }
            let registration = self.registration_for(slot);
            if registration.is_none() && matches!(owner, OwnerSelection::Native(_)) {
                self.fail(&mut order, slot, MISSING_NATIVE_OWNER);
                continue;
            }
            let Some(registration) = registration.filter(|_| {
                !self.already_done(slot)
                    && (slot != RecoverySlot::HookBarrierClassification || order.drain.is_some())
                    && (!delivers_wakes(slot) || order.barrier_complete())
            }) else {
                self.progress.publish(generation, slot);
                continue;
            };
            let result = registration.step.run(&self.ctx, order.input()).await;
            if !current() {
                return Ok(None);
            }
            let output = match result {
                Ok(output) => output,
                Err(error) => match error.into_ordinary(registration.family) {
                    Ok(message) => {
                        if hook_barrier_slot(slot) {
                            retryable = true;
                        } else {
                            self.ctx.degraded().mark(registration.family);
                        }
                        self.fail(&mut order, slot, &message);
                        continue;
                    }
                    Err(failure) => return Err(failure),
                },
            };
            match (slot, output) {
                (RecoverySlot::HookInboxDrain, StepOutput::Drain(drain)) => {
                    order.drain = Some(drain)
                }
                (RecoverySlot::HookBarrierClassification, StepOutput::Outcome(outcome)) => {
                    let carry = Carry::returned(outcome);
                    let complete = carry.complete;
                    order.carry = Some(carry);
                    if !complete {
                        retryable = true;
                        self.fail(
                            &mut order,
                            slot,
                            "the hook replay barrier is incomplete: an unresolved lookup failed",
                        );
                        continue;
                    }
                }
                (RecoverySlot::HookInboxDrain | RecoverySlot::HookBarrierClassification, _) => {
                    retryable = true;
                    self.fail(&mut order, slot, WRONG_OUTPUT);
                    continue;
                }
                (_, StepOutput::Done) => {}
                _ => {
                    self.fail(&mut order, slot, WRONG_OUTPUT);
                    continue;
                }
            }
            self.remember(slot);
            self.progress.succeed(generation, slot);
            arm_restart_policy(wake_host.as_deref(), &order, slot).await;
        }

        if !current() {
            return Ok(None);
        }
        if order.barrier_complete() {
            self.ctx.degraded().clear(BARRIER_DEGRADED);
        } else if order.drain.is_some() || order.failed.iter().copied().any(hook_barrier_slot) {
            self.ctx.degraded().mark(BARRIER_DEGRADED);
        }
        if order.failed.is_empty() {
            if !self.complete_native_recovery(&current).await? {
                return Ok(None);
            }
            row.ready();
        }
        self.progress.complete(generation);
        let reached = self.progress.current();
        Ok(
            (reached.spawn == generation && reached.complete && lease_and_stop_current())
                .then_some(NoWorkerRecoveryOutcome {
                    generation,
                    lease_epoch,
                    succeeded: reached.succeeded,
                    failed: reached.failed,
                    retryable,
                }),
        )
    }

    async fn complete_native_recovery(
        &self,
        current: &impl Fn() -> bool,
    ) -> Result<bool, StartFailure> {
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
                    entry.backend == RouteBackend::Native && !completed.contains(index)
                })
                .collect()
        };
        entries.sort_by_key(|(_, entry)| entry.family.start_rank());
        for (index, entry) in entries {
            if !current() {
                return Ok(false);
            }
            let result = run_recovery_complete(std::slice::from_ref(&entry), &self.ctx).await;
            if !current() {
                return Ok(false);
            }
            result?;
            self.completed_entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(index);
        }
        Ok(current())
    }
}

fn hook_barrier_slot(slot: RecoverySlot) -> bool {
    matches!(
        slot,
        RecoverySlot::HookInboxDrain | RecoverySlot::HookBarrierClassification
    )
}
