//! One write under a terminal lock the caller already holds: admission persists the latch and
//! types nothing, delivery reaches the runtime. The guard argument is the proof of the lock.

use std::io::Write as _;
use std::ops::ControlFlow;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::OwnedMutexGuard;

use super::{
    Coordinator, Delivery, Origin, Outcome, Refusal, Runtime, Stage, WriteFailure, WriteRequest,
    blocked_automatic, invalid_key, payload_fingerprint, refuse_pending_launch,
};
use crate::repository::Terminal;
use crate::write_api::Fence;

use super::verified_submit::VerifiedWriteGuard;

/// The attention prompt an answer belongs to. Its node compares it with the pane before typing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptIdentity {
    pub attention_id: String,
    pub fingerprint: String,
}

/// Whether a terminal row is still the one the caller resolved.
pub type RowCheck<'a> = &'a (dyn Fn(&Terminal) -> bool + Send + Sync);

/// A write whose latch is stored and which nothing has typed yet.
pub struct AdmittedWrite {
    request: WriteRequest,
    terminal: Terminal,
    runtime: Arc<dyn Runtime>,
    latch: bool,
}

pub(super) enum DeliveryMode<'a> {
    Ordinary,
    Prompt(&'a PromptIdentity),
    Guarded(&'a dyn VerifiedWriteGuard),
}

pub(super) fn require_row(terminal: &Terminal, same: Option<RowCheck<'_>>) -> Result<(), Refusal> {
    if same.is_none_or(|same| same(terminal)) {
        return Ok(());
    }
    Err(Refusal::Write(WriteFailure {
        stage: Stage::None,
        code: "terminal_changed".into(),
        detail: "the terminal changed after it was resolved".into(),
    }))
}

impl Coordinator {
    /// One logical write for a caller that already holds the terminal's lock from this
    /// coordinator's registry. A guard that covers another terminal is refused untyped.
    pub async fn write_held(
        &self,
        held: &OwnedMutexGuard<()>,
        request: WriteRequest,
    ) -> Result<Outcome, Refusal> {
        if !self.leases.covers(request.terminal_id, held) {
            return Err(Refusal::StaleLease);
        }
        match self.admit(held, request, None).await? {
            ControlFlow::Continue(admitted) => {
                self.deliver(held, admitted, DeliveryMode::Ordinary).await
            }
            ControlFlow::Break(outcome) => Ok(outcome),
        }
    }

    /// Every refusal and every `Break` here means that nothing was typed.
    pub(super) async fn admit(
        &self,
        _held: &OwnedMutexGuard<()>,
        request: WriteRequest,
        same: Option<RowCheck<'_>>,
    ) -> Result<ControlFlow<Outcome, AdmittedWrite>, Refusal> {
        if let Some(failure) = invalid_key(request.step.kind, &request.step.payload) {
            return Err(Refusal::Write(failure));
        }
        let terminal = self.require(request.terminal_id).await?;
        require_row(&terminal, same)?;
        refuse_pending_launch(&terminal, request.origin)?;
        let fingerprint = request
            .idempotency_key
            .as_ref()
            .map(|_| payload_fingerprint(&request.step));
        if let Some(fingerprint) = &fingerprint
            && let Some(entry) = terminal.unresolved_writes.get(&request.action_key)
        {
            if entry.get("payload_fingerprint").and_then(Value::as_str) != Some(fingerprint) {
                return Err(Refusal::IdempotencyConflict);
            }
            return Ok(ControlFlow::Break(Outcome::Uncertain {
                detail: "write outcome remains indeterminate".into(),
            }));
        }
        if let Some(blocked) = blocked_automatic(&terminal, &request.action_key, request.origin) {
            return Ok(ControlFlow::Break(blocked));
        }
        self.revalidate(request.terminal_id, request.origin, request.lease)
            .await?;
        let runtime = Arc::clone(self.runtime_for(&terminal)?);
        // An operator write without an idempotency key has no latch reader: its
        // replay guard is the lease registry's write sequence, and a daemon
        // restart ends the attachment itself.
        let latch = request.origin != Origin::Operator || request.idempotency_key.is_some();
        if latch {
            self.persist(
                request.terminal_id,
                &request.action_key,
                request.origin,
                fingerprint.as_deref(),
                same,
                None,
            )
            .await?;
        }
        Ok(ControlFlow::Continue(AdmittedWrite {
            request,
            terminal,
            runtime,
            latch,
        }))
    }

    /// Dispatch under the write fence, then settle the admitted latch.
    pub(super) async fn deliver(
        &self,
        _held: &OwnedMutexGuard<()>,
        admitted: AdmittedWrite,
        mode: DeliveryMode<'_>,
    ) -> Result<Outcome, Refusal> {
        let AdmittedWrite {
            request,
            terminal,
            runtime,
            latch,
        } = admitted;
        if !request.fence.as_ref().is_none_or(Fence::holds) {
            if latch {
                self.clear(request.terminal_id, &request.action_key).await?;
            }
            return Err(Refusal::RetiredToken);
        }
        // The latch stays: a lost lease cannot clear it.
        self.check_authority(Stage::None).map_err(Refusal::Write)?;
        let delivery = match mode {
            DeliveryMode::Ordinary => Some(runtime.write(&terminal, &request.step).await),
            DeliveryMode::Prompt(prompt) => {
                Some(runtime.write_answer(&terminal, &request.step, prompt).await)
            }
            DeliveryMode::Guarded(guard) => {
                guard
                    .dispatch_guarded(runtime.as_ref(), &terminal, &request.step)
                    .await
            }
        };
        let Some(delivery) = delivery else {
            // A guard that refused before dispatch can retire just this latch.
            if latch {
                self.clear(request.terminal_id, &request.action_key).await?;
            }
            return Err(Refusal::RetiredToken);
        };
        match delivery {
            Ok(Delivery::Delivered) => {
                if latch {
                    self.clear(request.terminal_id, &request.action_key).await?;
                }
                // Quarantine can change while the runtime is delivering the write.
                if request.origin == Origin::Operator
                    && self
                        .observe_operator_input(request.terminal_id)
                        .await
                        .is_err()
                {
                    // Delivery is already proven. A cleanup failure must not invite a retry.
                    let _ = writeln!(
                        std::io::stderr(),
                        "terminal {}: quarantine release failed after operator delivery",
                        request.terminal_id
                    );
                }
                Ok(Outcome::Delivered)
            }
            Ok(Delivery::Uncertain { detail }) => Ok(Outcome::Uncertain { detail }),
            Err(failure) => {
                if latch && failure.stage == Stage::None {
                    self.clear(request.terminal_id, &request.action_key).await?;
                }
                Err(Refusal::Write(failure))
            }
        }
    }
}
