use uuid::Uuid;

use super::verified_submit::{VerifiedWrite, VerifiedWriteGuard};
use super::{
    Coordinator, Delivery, Fence, Kind, Outcome, Refusal, SequenceReport, SequenceRequest,
    SequenceStep, Stage, Step, blocked_automatic, invalid_key, refuse_pending_launch,
};

type Stop = (Option<usize>, Result<Outcome, Refusal>);

impl Coordinator {
    /// One logical action as ordered steps under the terminal lock. It stops
    /// at the first step that is not delivered and reports that step.
    ///
    /// `latch: false` skips the write-ahead latch for an action whose steps are
    /// idempotent on the terminal, such as a composer drain; quarantine still
    /// applies to it.
    pub async fn run_sequence(&self, request: SequenceRequest) -> SequenceReport {
        self.run_sequence_with_guard(request, None).await
    }

    /// Run an ordered action that must recheck the composer before every write.
    pub async fn run_guarded_sequence(
        &self,
        request: SequenceRequest,
        guard: &dyn VerifiedWriteGuard,
    ) -> SequenceReport {
        self.run_sequence_with_guard(request, Some(guard)).await
    }

    async fn run_sequence_with_guard(
        &self,
        request: SequenceRequest,
        guard: Option<&dyn VerifiedWriteGuard>,
    ) -> SequenceReport {
        let _held = self.acquire(request.terminal_id).await;
        let (step, result) = match self.sequence_locked(&request, guard).await {
            Ok(outcome) => (None, Ok(outcome)),
            Err(stop) => stop,
        };
        SequenceReport { step, result }
    }

    async fn sequence_locked(
        &self,
        request: &SequenceRequest,
        guard: Option<&dyn VerifiedWriteGuard>,
    ) -> Result<Outcome, Stop> {
        let id = request.terminal_id;
        let key = request.action_key.as_str();
        let preflight = |error| (None, Err(error));
        for (index, step) in request.steps.iter().enumerate() {
            if let SequenceStep::Write(step) = step
                && let Some(failure) = invalid_key(step.kind, &step.payload)
            {
                return Err((Some(index), Err(Refusal::Write(failure))));
            }
        }
        let terminal = self.require(id).await.map_err(preflight)?;
        refuse_pending_launch(&terminal, request.origin).map_err(preflight)?;
        if let Some(blocked) = blocked_automatic(&terminal, key, request.origin) {
            return Ok(blocked);
        }
        let runtime = self.runtime_for(&terminal).map_err(preflight)?;
        if request.latch {
            self.revalidate(id, request.origin, request.lease)
                .await
                .map_err(preflight)?;
            self.persist(id, key, request.origin, None, None, None)
                .await
                .map_err(preflight)?;
        }
        let mut dispatched = false;
        for (index, step) in request.steps.iter().enumerate() {
            let step = match step {
                SequenceStep::Delay(delay) => {
                    tokio::time::sleep(*delay).await;
                    continue;
                }
                SequenceStep::Write(step) => step,
            };
            if let Err(refusal) = self.revalidate(id, request.origin, request.lease).await {
                return Err(self
                    .stop_sequence(id, key, !dispatched, index, refusal)
                    .await);
            }
            let write = verified_write(step);
            if let Some(guard) = guard
                && !guard.allows(&terminal, write).await
            {
                return Err(self
                    .stop_sequence(id, key, !dispatched, index, Refusal::RetiredToken)
                    .await);
            }
            if !request.fence.as_ref().is_none_or(Fence::holds) {
                return Err(self
                    .stop_sequence(id, key, !dispatched, index, Refusal::RetiredToken)
                    .await);
            }
            let stage = if dispatched {
                Stage::Partial
            } else {
                Stage::None
            };
            if let Err(failure) = self.check_authority(stage) {
                // The latch stays: a lost lease cannot clear it.
                return Err(self
                    .stop_sequence(id, key, false, index, Refusal::Write(failure))
                    .await);
            }
            let result = match guard {
                Some(guard) => {
                    guard.before_dispatch(write);
                    match guard.expected_input_revision() {
                        Some(revision) => match guard.composer_ledger() {
                            Some(ledger) => Some(
                                runtime
                                    .write_with_input_revision(&terminal, step, ledger, revision)
                                    .await,
                            ),
                            None => None,
                        },
                        None => {
                            guard
                                .dispatch_guarded(runtime.as_ref(), &terminal, step)
                                .await
                        }
                    }
                }
                None => Some(runtime.write(&terminal, step).await),
            };
            let Some(result) = result else {
                return Err(self
                    .stop_sequence(id, key, !dispatched, index, Refusal::RetiredToken)
                    .await);
            };
            let earlier = dispatched;
            dispatched = true;
            match result {
                Ok(Delivery::Delivered) => {}
                Ok(Delivery::Uncertain { detail }) => {
                    return Err((Some(index), Ok(Outcome::Uncertain { detail })));
                }
                Err(failure) => {
                    let release = !earlier && failure.stage == Stage::None;
                    return Err(self
                        .stop_sequence(id, key, release, index, Refusal::Write(failure))
                        .await);
                }
            }
        }
        self.clear(id, key).await.map_err(preflight)?;
        Ok(Outcome::Delivered)
    }

    /// A refusal ends the sequence; its latch is released only when no step
    /// could have emitted bytes.
    async fn stop_sequence(
        &self,
        id: Uuid,
        key: &str,
        release: bool,
        index: usize,
        refusal: Refusal,
    ) -> Stop {
        if release && let Err(error) = self.clear(id, key).await {
            return (Some(index), Err(error));
        }
        (Some(index), Err(refusal))
    }
}

fn verified_write(step: &Step) -> VerifiedWrite {
    match step.kind {
        Kind::Key if step.payload == "enter" => VerifiedWrite::Enter,
        Kind::Key | Kind::Input => VerifiedWrite::Control,
        Kind::Text | Kind::Paste => VerifiedWrite::Paste,
    }
}
