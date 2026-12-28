use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::handoff_dispatch::DeliveryClaim;
use gobby_sessions::tail_cursor::TailCursor;
use gobby_sessions::transcript_service::HubTranscripts;
use gobby_terminals::composer_ledger::{ComposerLedger, ComposerRead};
use gobby_terminals::hold::HoldError;
use gobby_terminals::write::verified_submit::{
    ComposerKey, ComposerProbe, ComposerState, VerifiedSubmitOutcome, VerifiedSubmitRequest,
};
use gobby_terminals::write::{Delivery, Refusal};
use gobby_terminals::write_api::{ActionHold, ActionHoldError, Route};
use gobby_workflows::event::SessionSource;
use tokio::sync::{Mutex, watch};

use super::compact_controls::open_compact_cursor;
use super::{
    ComposerAttempt, ContinuationHost, InitialWipeCheck, NativeContinuationHost, PROOF_POLL,
    PROOF_WINDOW, PromptReceiptBook, Target, VerifiedLocalPane, WriteCheck, holds,
    wipe_still_allowed,
};
use crate::hook_handoff_delivery::command::{
    CompactComposer, InterruptFailure, Renewal, Submission,
};
use crate::run_terminal::RunHost;

pub(crate) struct NativeCompactComposer {
    pub pool: Arc<Pool>,
    pub route: Arc<Route>,
    pub hold: ActionHold,
    pub ledger: Arc<Mutex<ComposerLedger>>,
    pub probe: Arc<dyn ComposerProbe>,
    pub pane: Arc<dyn VerifiedLocalPane>,
    pub receipts: Arc<PromptReceiptBook>,
    pub target: Target,
    pub request: VerifiedSubmitRequest,
    pub baseline: OnceLock<i64>,
    pub claim: OnceLock<Arc<DeliveryClaim>>,
    pub preparation_failure: OnceLock<InterruptFailure>,
    pub transcript: Option<(HubTranscripts, PathBuf)>,
    pub shutdown: watch::Receiver<bool>,
    pub screen: Arc<dyn RunHost>,
    pub compact_cursor: Arc<Mutex<Option<(&'static str, TailCursor)>>>,
}

impl NativeCompactComposer {
    pub(super) fn host(&self) -> NativeContinuationHost<'_> {
        NativeContinuationHost {
            compact_claim: self.claim.get().map(Arc::as_ref),
            handoff_attempt: None,
            pool: &self.pool,
            writer: self.route.coordinator(),
            action_hold: Some(&self.hold),
            ledger: &self.ledger,
            probe: &*self.probe,
            pane: &*self.pane,
            receipts: &*self.receipts,
        }
    }

    async fn capture_ready(&self, host: &NativeContinuationHost<'_>) -> bool {
        let Ok(Some(turn)) = host.turn(&self.target).await else {
            return false;
        };
        !*self.shutdown.borrow()
            && turn.compact_writable()
            && turn.status != "active"
            && *self.baseline.get_or_init(|| turn.generation) == turn.generation
    }
}

impl CompactComposer for NativeCompactComposer {
    fn bind_claim(&self, claim: Arc<DeliveryClaim>) {
        let _ = self.claim.set(claim);
    }

    fn renew(&self) -> BoxFut<'_, Renewal> {
        Box::pin(async {
            match self.hold.renew().await {
                Ok(()) => Renewal::Renewed,
                Err(ActionHoldError::Gate(HoldError::EffectInFlight)) => Renewal::EffectInFlight,
                Err(_) => Renewal::Lost,
            }
        })
    }

    fn has_exact_command<'a>(&'a self, command: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let host = self.host();
            if command != self.request.text || !self.capture_ready(&host).await {
                return false;
            }
            let Ok(Some(attempt)) = host
                .acquire_native(&self.target, self.baseline.get().copied())
                .await
            else {
                return false;
            };
            holds(&attempt.read_ledger().await, command)
                && matches!(attempt.lease.probe(host.probe).await,
                    Ok(ComposerState::Draft(text)) if text == command)
                && attempt.writable().await
        })
    }

    fn prepare<'a>(&'a self, command: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move {
            if command != self.request.text {
                return false;
            }
            match self.prepare_turn().await {
                Ok(ready) => ready,
                Err(failure) => {
                    let _ = self.preparation_failure.set(failure);
                    false
                }
            }
        })
    }

    fn preparation_failure(&self) -> Option<InterruptFailure> {
        self.preparation_failure.get().copied()
    }

    fn wipe(&self) -> BoxFut<'_, bool> {
        Box::pin(async {
            if *self.shutdown.borrow() {
                return false;
            }
            let host = self.host();
            let Ok(Some(attempt)) = host
                .acquire_native(&self.target, self.baseline.get().copied())
                .await
            else {
                return false;
            };
            if self.target.source == SessionSource::Droid
                && self.droid_modal(&attempt, false).await != Some(false)
            {
                return false;
            }
            let guard = InitialWipeCheck {
                attempt: &attempt,
                prompt: &self.request.text,
            };
            if !matches!(
                attempt
                    .lease
                    .wipe_composer(&self.request, host.probe, &guard, PROOF_WINDOW, PROOF_POLL,)
                    .await,
                Ok(true)
            ) {
                return false;
            }
            let id = self.pane.terminal_id().to_string();
            let mut ledger = self.ledger.lock().await;
            if !wipe_still_allowed(ledger.tracked_read_for_delivery(&id), &self.request.text) {
                return false;
            }
            ledger.release(&id);
            true
        })
    }

    fn submit<'a>(&'a self, command: &'a str, enter_only: bool) -> BoxFut<'a, Submission> {
        Box::pin(async move {
            if command != self.request.text || *self.shutdown.borrow() {
                return Submission::Refused;
            }
            let host = self.host();
            let Ok(Some(attempt)) = host
                .acquire_native(&self.target, self.baseline.get().copied())
                .await
            else {
                return Submission::Refused;
            };
            let observed = if enter_only {
                let state = attempt.read_ledger().await;
                if !holds(&state, command) {
                    return Submission::Refused;
                }
                Some(state)
            } else {
                None
            };
            let guard = WriteCheck {
                attempt: &attempt,
                prompt: command,
                observed,
                receipt: None,
            };
            let droid = self.target.source == SessionSource::Droid;
            if droid && self.droid_modal(&attempt, false).await != Some(false) {
                return Submission::Refused;
            }
            let cursor = open_compact_cursor(self.target.source, self.transcript.clone()).await;
            *self.compact_cursor.lock().await = cursor;
            let submission = if enter_only {
                match attempt
                    .lease
                    .composer_key(&self.request, ComposerKey::Enter, host.probe, &guard)
                    .await
                {
                    Ok(Some(Delivery::Delivered)) => Submission::Submitted,
                    Ok(Some(Delivery::Uncertain { .. })) | Err(Refusal::Write(_)) => {
                        Submission::Unconfirmed
                    }
                    _ => Submission::Refused,
                }
            } else {
                let request = VerifiedSubmitRequest {
                    terminal_id: self.request.terminal_id,
                    action_key: self.request.action_key.clone(),
                    idempotency_key: self.request.idempotency_key.clone(),
                    text: command.to_owned(),
                };
                match attempt
                    .lease
                    .submit(request, host.probe, Some(&guard))
                    .await
                {
                    Ok(VerifiedSubmitOutcome::Verified) => Submission::Submitted,
                    Ok(VerifiedSubmitOutcome::Unverified) | Err(Refusal::Write(_)) => {
                        Submission::Unconfirmed
                    }
                    _ => Submission::Refused,
                }
            };
            if droid && submission == Submission::Submitted {
                return self.confirm_droid_modal(&attempt).await;
            }
            submission
        })
    }
}
