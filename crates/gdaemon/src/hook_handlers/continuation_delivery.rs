//! Dormant typed delivery for a settled SessionStart continuation.

use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_agents::turn::DatabaseTurnReducer;
use gobby_core::admission::VerifiedSocketPeer;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::{hook_rows::HookMutationScope, model::SessionRow};
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use gobby_terminals::repository::{self, Backend, Ownership, RepositoryError, State, Terminal};
use gobby_terminals::write::verified_submit::{
    ComposerKey, ComposerProbe, ComposerState, VerifiedSubmitLease, VerifiedSubmitOutcome,
    VerifiedSubmitRequest, VerifiedWrite, VerifiedWriteGuard,
};
use gobby_terminals::write::{Coordinator, Delivery as WriteDelivery, Refusal, Stage};
use gobby_terminals::write_api::ActionHold;
use gobby_workflows::event::SessionSource;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep_until};
use uuid::Uuid;

use super::agent::PromptReceiptPublisher;
use super::compact_continuation::{ContinuationError, Delivery, Effect, Target, TypedDelivery};
use super::session_start::terminal_owner::{
    LocalCliProof,
    native::{Verification, verify_terminal},
};

mod compact_composer;
mod compact_controls;
pub(crate) use compact_controls::open_compact_cursor;
mod receipt_book;
mod recovered_pane;

pub(crate) use compact_composer::NativeCompactComposer;
pub use receipt_book::{PromptReceipt, PromptReceiptBook, PromptReceipts};
pub(crate) use recovered_pane::RecoveredLocalPane;

const PROOF_WINDOW: Duration = Duration::from_secs(5);
const PROOF_POLL: Duration = Duration::from_millis(200);
const RETRIES: usize = 2;

/// One read of the admitted session and its current turn.
pub struct TurnState {
    pub status: String,
    pub generation: i64,
    pub has_input_or_approval_wait: bool,
}

impl TurnState {
    pub(crate) fn writable(&self) -> bool {
        !self.has_input_or_approval_wait
            && matches!(
                self.status.as_str(),
                "active" | "paused" | "waiting" | "idle" | "awaiting_handoff"
            )
    }
}

/// Whether terminal input may have reached the composer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalWrite {
    Delivered,
    Uncertain,
    Refused,
}

/// An acquired composer for the verified local terminal. Dropping it releases the lock.
pub trait ComposerAttempt: Send + Sync {
    fn writable(&self) -> BoxFut<'_, bool>;
    fn turn(&self) -> BoxFut<'_, Effect<Option<TurnState>>>;
    fn watch_prompt<'a>(
        &'a self,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<Box<dyn PromptReceipt + 'a>>>;
    fn acknowledge_command(&self, command: &'static str) -> BoxFut<'_, Effect<bool>>;
    fn read(&self) -> BoxFut<'_, Effect<ComposerRead>>;
    fn wipe_initial<'a>(
        &'a self,
        prompt: &'a str,
        observed: ComposerRead,
    ) -> BoxFut<'a, Effect<bool>>;
    fn drain<'a>(&'a self, prompt: &'a str, observed: ComposerRead) -> BoxFut<'a, Effect<bool>>;
    fn prove_empty(&self) -> BoxFut<'_, Effect<bool>>;
    /// Revalidate both writes and arm only at the admitted Enter dispatch.
    fn type_and_submit<'a>(
        &'a self,
        prompt: &'a str,
        receipt: &'a dyn PromptReceipt,
    ) -> BoxFut<'a, Effect<TerminalWrite>>;
    /// Revalidate the observed composer and arm at the admitted Enter dispatch.
    fn enter<'a>(
        &'a self,
        prompt: &'a str,
        observed: ComposerRead,
        receipt: &'a dyn PromptReceipt,
    ) -> BoxFut<'a, Effect<TerminalWrite>>;
}

/// Both reads recheck the target against the current scoped session and pane binding.
/// A missing or replaced binding returns `None`.
pub trait ContinuationHost: Send + Sync {
    fn turn<'a>(&'a self, target: &'a Target) -> BoxFut<'a, Effect<Option<TurnState>>>;
    fn acquire<'a>(
        &'a self,
        target: &'a Target,
        baseline: Option<i64>,
    ) -> BoxFut<'a, Effect<Option<Box<dyn ComposerAttempt + 'a>>>>;
}

/// Existing owner of the request-local CLI process and controlling-tty proof.
pub trait VerifiedLocalPane: Send + Sync {
    fn terminal_id(&self) -> Uuid;
    /// Recheck the admitted caller's CLI birth, live OS tty and native shell birth.
    /// Refuse a missing or mismatched observation. The hook payload cannot supply proof.
    fn still_current<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, bool>;
}

/// A terminal and its admitted local CLI identity.
pub struct NativeLocalPane {
    terminal_id: Uuid,
    proof: LocalCliProof,
}

impl NativeLocalPane {
    /// Bind a local terminal to the process identity from the admitted socket peer.
    pub async fn from_admitted_peer(terminal_id: Uuid, peer: &VerifiedSocketPeer) -> Option<Self> {
        let proof = LocalCliProof::from_verified_peer(peer).await?;
        Some(Self { terminal_id, proof })
    }
}

impl VerifiedLocalPane for NativeLocalPane {
    fn terminal_id(&self) -> Uuid {
        self.terminal_id
    }

    fn still_current<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, bool> {
        Box::pin(async move {
            terminal.id == self.terminal_id
                && terminal.state == State::Live
                && terminal.backend == Backend::Native
                && terminal.ownership == Ownership::Gobby
                && matches!(
                    verify_terminal(&self.proof, terminal).await,
                    Verification::Verified
                )
        })
    }
}

/// Receipt publisher for one BEFORE_AGENT caller, derived from its admitted peer.
pub struct NativePromptPublisher<'a> {
    pool: &'a Pool,
    book: &'a PromptReceiptBook,
    pane: NativeLocalPane,
}

impl<'a> NativePromptPublisher<'a> {
    pub async fn from_admitted_peer(
        pool: &'a Pool,
        book: &'a PromptReceiptBook,
        terminal_id: Uuid,
        peer: &VerifiedSocketPeer,
    ) -> Option<Self> {
        let pane = NativeLocalPane::from_admitted_peer(terminal_id, peer).await?;
        Some(Self { pool, book, pane })
    }
}

impl PromptReceiptPublisher for NativePromptPublisher<'_> {
    fn publish<'a>(
        &'a self,
        session: &'a SessionRow,
        prompt: &'a str,
        occurred_at: DateTime<Utc>,
        generation: i64,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if !self.book.watching(session.id) {
                return;
            }
            let id = self.pane.terminal_id();
            let scope = HookMutationScope {
                machine_id: session.machine_id,
                project_id: session.project_id,
            };
            let state = DatabaseTurnReducer::continuation_state(
                self.pool,
                session.id,
                scope,
                &session.source,
                &session.external_id,
                id,
            )
            .await;
            if !matches!(state, Ok(Some((status, current, false))) if status == "active" && current == generation)
            {
                return;
            }
            let Ok(Some(terminal)) = self
                .pool
                .read_snapshot(async |tx| repository::get(tx, id).await)
                .await
            else {
                return;
            };
            if terminal.session_id == Some(session.id)
                && terminal.machine_id == session.machine_id
                && terminal.project_id == session.project_id
                && self.pane.still_current(&terminal).await
            {
                self.book
                    .publish(session.id, &terminal, prompt, occurred_at, generation);
            }
        })
    }
}

/// Terminal and turn services for a continuation against one proven local pane.
/// The writer's runtime must record writes and host input in this same ledger
/// before the next guard check.
pub struct NativeContinuationHost<'a> {
    pub compact_claim: Option<&'a gobby_sessions::handoff_dispatch::DeliveryClaim>,
    pub handoff_attempt: Option<&'a str>,
    pub pool: &'a Pool,
    pub writer: &'a Coordinator,
    pub action_hold: Option<&'a ActionHold>,
    pub ledger: &'a Mutex<ComposerLedger>,
    pub probe: &'a dyn ComposerProbe,
    pub pane: &'a dyn VerifiedLocalPane,
    pub receipts: &'a dyn PromptReceipts,
}

impl NativeContinuationHost<'_> {
    async fn acquire_native<'a>(
        &'a self,
        target: &'a Target,
        baseline: Option<i64>,
    ) -> Effect<Option<NativeAttempt<'a>>> {
        let terminal_id = self.pane.terminal_id();
        let lease = if let Some(hold) = self.action_hold {
            let Ok(lease) = self
                .writer
                .lock_verified_submit_under_hold(terminal_id, hold)
                .await
            else {
                return Ok(None);
            };
            lease
        } else {
            self.writer.lock_verified_submit(terminal_id).await
        };
        let Some(terminal) = self.terminal().await? else {
            return Ok(None);
        };
        if self.bound_turn(target, &terminal).await?.is_none() {
            return Ok(None);
        }
        Ok(Some(NativeAttempt {
            host: self,
            target,
            lease,
            terminal,
            baseline,
        }))
    }

    async fn binding_matches(&self, target: &Target, terminal: &Terminal) -> bool {
        terminal.state == State::Live
            && terminal.id == self.pane.terminal_id()
            && terminal.session_id == Some(target.session_id)
            && terminal.machine_id == target.scope.machine_id
            && terminal.project_id == target.scope.project_id
            && self.pane.still_current(terminal).await
    }

    async fn bound_turn(&self, target: &Target, terminal: &Terminal) -> Effect<Option<TurnState>> {
        if !self.binding_matches(target, terminal).await {
            return Ok(None);
        }
        if let Some(claim) = self.compact_claim
            && (claim.session_id != target.session_id
                || !claim.is_current(self.pool).await.unwrap_or(false))
        {
            return Ok(None);
        }
        if let Some(expected) = self.handoff_attempt
            && !matches!(
                super::compact_continuation::current_attempt(self.pool, target.session_id).await?,
                Some((attempt, true)) if attempt == expected
            )
        {
            return Ok(None);
        }
        self.turn_state(target, terminal.id).await
    }

    async fn turn_state(&self, target: &Target, terminal_id: Uuid) -> Effect<Option<TurnState>> {
        let state = DatabaseTurnReducer::continuation_state(
            self.pool,
            target.session_id,
            target.scope,
            target.source.as_str(),
            &target.external_id,
            terminal_id,
        )
        .await
        .map_err(|_| ContinuationError::Unavailable("continuation turn state"))?;
        Ok(state.map(
            |(status, generation, has_input_or_approval_wait)| TurnState {
                status,
                generation,
                has_input_or_approval_wait,
            },
        ))
    }

    async fn terminal(&self) -> Effect<Option<Terminal>> {
        let terminal_id = self.pane.terminal_id();
        self.pool
            .read_snapshot(async |tx| repository::get(tx, terminal_id).await)
            .await
            .map_err(|error| match error {
                RepositoryError::Database(error) => ContinuationError::Storage(error),
                RepositoryError::Encoding(_) => {
                    ContinuationError::Unavailable("continuation terminal row")
                }
            })
    }
}

impl ContinuationHost for NativeContinuationHost<'_> {
    fn turn<'a>(&'a self, target: &'a Target) -> BoxFut<'a, Effect<Option<TurnState>>> {
        Box::pin(async move {
            let Some(terminal) = self.terminal().await? else {
                return Ok(None);
            };
            self.bound_turn(target, &terminal).await
        })
    }

    fn acquire<'a>(
        &'a self,
        target: &'a Target,
        baseline: Option<i64>,
    ) -> BoxFut<'a, Effect<Option<Box<dyn ComposerAttempt + 'a>>>> {
        Box::pin(async move {
            Ok(self
                .acquire_native(target, baseline)
                .await?
                .map(|attempt| Box::new(attempt) as Box<dyn ComposerAttempt + 'a>))
        })
    }
}

struct NativeAttempt<'a> {
    host: &'a NativeContinuationHost<'a>,
    target: &'a Target,
    lease: VerifiedSubmitLease<'a>,
    terminal: Terminal,
    baseline: Option<i64>,
}

impl NativeAttempt<'_> {
    fn request(&self, prompt: &str) -> VerifiedSubmitRequest {
        let action_key = format!("continuation:{}", self.target.session_id);
        VerifiedSubmitRequest {
            terminal_id: self.terminal.id,
            idempotency_key: action_key.clone(),
            action_key,
            text: prompt.to_owned(),
        }
    }

    fn same_pane(&self, terminal: &Terminal) -> bool {
        terminal.id == self.terminal.id
            && terminal.host_epoch == self.terminal.host_epoch
            && terminal.locator_key == self.terminal.locator_key
            && terminal.attempt_generation == self.terminal.attempt_generation
    }

    async fn read_ledger(&self) -> ComposerRead {
        self.host
            .ledger
            .lock()
            .await
            .read_for_delivery(&self.terminal.id.to_string())
    }
}

impl ComposerAttempt for NativeAttempt<'_> {
    fn writable(&self) -> BoxFut<'_, bool> {
        Box::pin(async move {
            let Ok(Some(current)) = self.host.terminal().await else {
                return false;
            };
            self.same_pane(&current)
                && matches!(self.host.bound_turn(self.target, &current).await,
                Ok(Some(turn)) if Some(turn.generation) == self.baseline
                    && if self.host.compact_claim.is_some() {
                        turn.compact_writable() && turn.status != "active"
                    } else {
                        turn.writable()
                    })
        })
    }

    fn turn(&self) -> BoxFut<'_, Effect<Option<TurnState>>> {
        Box::pin(async move {
            let turn = self.host.turn_state(self.target, self.terminal.id).await?;
            let Some(current) = self.host.terminal().await? else {
                return Ok(None);
            };
            if self.same_pane(&current) && self.host.binding_matches(self.target, &current).await {
                return Ok(turn);
            }
            Ok(None)
        })
    }

    fn watch_prompt<'a>(
        &'a self,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<Box<dyn PromptReceipt + 'a>>> {
        self.host
            .receipts
            .watch(self.target, &self.terminal, prompt)
    }

    fn acknowledge_command(&self, command: &'static str) -> BoxFut<'_, Effect<bool>> {
        Box::pin(async move {
            let Some(terminal) = self.host.terminal().await? else {
                return Ok(false);
            };
            if !self.same_pane(&terminal)
                || self
                    .host
                    .bound_turn(self.target, &terminal)
                    .await?
                    .is_none()
            {
                return Ok(false);
            }
            self.host
                .ledger
                .lock()
                .await
                .record_command_consumed(&terminal.id.to_string(), command);
            Ok(true)
        })
    }

    fn read(&self) -> BoxFut<'_, Effect<ComposerRead>> {
        Box::pin(async { Ok(self.read_ledger().await) })
    }

    fn wipe_initial<'a>(
        &'a self,
        prompt: &'a str,
        observed: ComposerRead,
    ) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async move {
            let terminal_id = self.terminal.id.to_string();
            if self
                .host
                .ledger
                .lock()
                .await
                .tracked_read_for_delivery(&terminal_id)
                != Some(observed)
            {
                return Ok(false);
            }
            let guard = InitialWipeCheck {
                attempt: self,
                prompt,
            };
            let request = self.request(prompt);
            if !matches!(
                self.lease
                    .wipe_composer(&request, self.host.probe, &guard, PROOF_WINDOW, PROOF_POLL)
                    .await,
                Ok(true)
            ) {
                return Ok(false);
            }
            let mut ledger = self.host.ledger.lock().await;
            if !wipe_still_allowed(ledger.tracked_read_for_delivery(&terminal_id), prompt) {
                return Ok(false);
            }
            ledger.release(&terminal_id);
            Ok(true)
        })
    }

    fn drain<'a>(&'a self, prompt: &'a str, observed: ComposerRead) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async move {
            let ComposerRead::Held {
                text: Some(text),
                unsubmitted,
            } = &observed
            else {
                return Ok(false);
            };
            if !unsubmitted && text != prompt {
                return Ok(false);
            }
            // A dispatched Enter may have removed the draft before its hook arrives.
            // Retire only the exact stale ledger entry, without erasing the screen.
            if holds(&observed, prompt)
                && matches!(
                    self.lease.probe(self.host.probe).await,
                    Ok(ComposerState::Empty)
                )
                && self.writable().await
            {
                let terminal_id = self.terminal.id.to_string();
                let mut ledger = self.host.ledger.lock().await;
                if ledger.read_for_delivery(&terminal_id) != observed {
                    return Ok(false);
                }
                ledger.record_drain(&terminal_id);
                return Ok(true);
            }
            let key = ComposerKey::EraseLeft(text.chars().count());
            let guard = WriteCheck {
                attempt: self,
                prompt,
                observed: Some(observed),
                receipt: None,
            };
            if !matches!(
                self.lease
                    .composer_key(&self.request(prompt), key, self.host.probe, &guard)
                    .await,
                Ok(Some(WriteDelivery::Delivered))
            ) || !matches!(
                self.lease.probe(self.host.probe).await,
                Ok(ComposerState::Empty)
            ) {
                return Ok(false);
            }
            let terminal_id = self.terminal.id.to_string();
            let mut ledger = self.host.ledger.lock().await;
            match ledger.read_for_delivery(&terminal_id) {
                ComposerRead::Held { text: None, .. } => ledger.record_drain(&terminal_id),
                state if Some(&state) == guard.observed.as_ref() => {
                    ledger.record_drain(&terminal_id)
                }
                ComposerRead::Empty => {}
                _ => return Ok(false),
            }
            Ok(true)
        })
    }

    fn prove_empty(&self) -> BoxFut<'_, Effect<bool>> {
        Box::pin(async {
            Ok(self.read_ledger().await == ComposerRead::Empty
                && matches!(
                    self.lease.probe(self.host.probe).await,
                    Ok(ComposerState::Empty)
                ))
        })
    }

    fn type_and_submit<'a>(
        &'a self,
        prompt: &'a str,
        receipt: &'a dyn PromptReceipt,
    ) -> BoxFut<'a, Effect<TerminalWrite>> {
        Box::pin(async move {
            let guard = WriteCheck {
                attempt: self,
                prompt,
                observed: None,
                receipt: Some(receipt),
            };
            let outcome = self
                .lease
                .submit(self.request(prompt), self.host.probe, Some(&guard))
                .await;
            Ok(match outcome {
                Ok(VerifiedSubmitOutcome::Verified) => TerminalWrite::Delivered,
                Ok(
                    VerifiedSubmitOutcome::ComposerOccupied
                    | VerifiedSubmitOutcome::ComposerUnknown,
                ) => TerminalWrite::Refused,
                Err(Refusal::Write(failure)) if failure.stage == Stage::None => {
                    TerminalWrite::Refused
                }
                _ => TerminalWrite::Uncertain,
            })
        })
    }

    fn enter<'a>(
        &'a self,
        prompt: &'a str,
        observed: ComposerRead,
        receipt: &'a dyn PromptReceipt,
    ) -> BoxFut<'a, Effect<TerminalWrite>> {
        Box::pin(async move {
            let guard = WriteCheck {
                attempt: self,
                prompt,
                observed: Some(observed),
                receipt: Some(receipt),
            };
            let outcome = self
                .lease
                .composer_key(
                    &self.request(prompt),
                    ComposerKey::Enter,
                    self.host.probe,
                    &guard,
                )
                .await;
            Ok(match outcome {
                Ok(Some(WriteDelivery::Delivered)) => TerminalWrite::Delivered,
                Ok(None) => TerminalWrite::Refused,
                Err(Refusal::Write(failure)) if failure.stage == Stage::None => {
                    TerminalWrite::Refused
                }
                _ => TerminalWrite::Uncertain,
            })
        })
    }
}

struct InitialWipeCheck<'a> {
    attempt: &'a NativeAttempt<'a>,
    prompt: &'a str,
}

impl VerifiedWriteGuard for InitialWipeCheck<'_> {
    fn allows<'a>(&'a self, terminal: &'a Terminal, write: VerifiedWrite) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let attempt = self.attempt;
            if !matches!(write, VerifiedWrite::Drain)
                || !attempt.same_pane(terminal)
                || !attempt.writable().await
            {
                return false;
            }
            let ledger = attempt.host.ledger.lock().await;
            wipe_still_allowed(
                ledger.tracked_read_for_delivery(&terminal.id.to_string()),
                self.prompt,
            )
        })
    }
}

struct WriteCheck<'a> {
    attempt: &'a NativeAttempt<'a>,
    prompt: &'a str,
    observed: Option<ComposerRead>,
    receipt: Option<&'a dyn PromptReceipt>,
}

impl VerifiedWriteGuard for WriteCheck<'_> {
    fn allows<'a>(&'a self, terminal: &'a Terminal, write: VerifiedWrite) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let attempt = self.attempt;
            let state = attempt.read_ledger().await;
            let expected_text = match (write, self.observed.as_ref()) {
                (VerifiedWrite::Paste, _) if state == ComposerRead::Empty => None,
                (VerifiedWrite::Enter, Some(ComposerRead::Empty))
                    if state == ComposerRead::Empty =>
                {
                    None
                }
                (
                    VerifiedWrite::Enter | VerifiedWrite::ResumeEnter | VerifiedWrite::Drain,
                    Some(observed),
                ) if &state == observed => {
                    let ComposerRead::Held {
                        text: Some(text),
                        unsubmitted,
                    } = &state
                    else {
                        return false;
                    };
                    if !unsubmitted && text != self.prompt {
                        return false;
                    }
                    Some(text.as_str())
                }
                (VerifiedWrite::Enter, None) if holds(&state, self.prompt) => Some(self.prompt),
                _ => return false,
            };
            let screen = attempt.lease.probe(attempt.host.probe).await;
            let proven = match (screen, expected_text) {
                (Ok(ComposerState::Empty), None) => true,
                (Ok(ComposerState::Empty), Some(_))
                    if matches!(write, VerifiedWrite::Enter)
                        && matches!(
                            state,
                            ComposerRead::Held {
                                unsubmitted: false,
                                ..
                            }
                        ) =>
                {
                    true
                }
                (Ok(ComposerState::Draft(draft)), Some(expected)) => draft == expected,
                _ => false,
            };
            if !proven || !attempt.same_pane(terminal) {
                return false;
            }
            attempt.writable().await && attempt.read_ledger().await == state
        })
    }

    fn before_dispatch(&self, write: VerifiedWrite) {
        if matches!(write, VerifiedWrite::Enter | VerifiedWrite::ResumeEnter)
            && let Some(receipt) = self.receipt
        {
            receipt.arm();
        }
    }
}

pub struct ContinuationDelivery<H> {
    host: H,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Confirmation {
    Confirmed,
    Halted,
    Retry,
}

struct Submission<'a> {
    prompt: &'a str,
    baseline: i64,
    attempt: &'a dyn ComposerAttempt,
    receipt: &'a dyn PromptReceipt,
}

impl Submission<'_> {
    async fn confirmation(&self) -> Confirmation {
        let deadline = Instant::now() + PROOF_WINDOW;
        let mut halted = false;
        loop {
            let Ok(Some(turn)) = self.attempt.turn().await else {
                return Confirmation::Halted;
            };
            if turn.generation > self.baseline
                && self
                    .receipt
                    .confirmed_generation()
                    .is_some_and(|generation| {
                        generation > self.baseline && generation <= turn.generation
                    })
            {
                return Confirmation::Confirmed;
            }
            halted |= !turn.writable() || turn.generation != self.baseline;
            let now = Instant::now();
            if now >= deadline {
                return if halted {
                    Confirmation::Halted
                } else {
                    Confirmation::Retry
                };
            }
            sleep_until(deadline.min(now + PROOF_POLL)).await;
        }
    }

    async fn enter(&self, observed: ComposerRead) -> TerminalWrite {
        if !self.attempt.writable().await {
            return TerminalWrite::Refused;
        }
        self.attempt
            .enter(self.prompt, observed, self.receipt)
            .await
            .unwrap_or(TerminalWrite::Uncertain)
    }

    async fn paste(&self) -> TerminalWrite {
        if !matches!(self.attempt.prove_empty().await, Ok(true)) || !self.attempt.writable().await {
            return TerminalWrite::Refused;
        }
        self.attempt
            .type_and_submit(self.prompt, self.receipt)
            .await
            .unwrap_or(TerminalWrite::Uncertain)
    }

    async fn drain(&self, observed: ComposerRead) -> bool {
        self.attempt.writable().await
            && matches!(self.attempt.drain(self.prompt, observed).await, Ok(true))
    }

    async fn initial_write(&self) -> TerminalWrite {
        match self.attempt.read().await {
            Ok(observed) if holds(&observed, self.prompt) => self.enter(observed).await,
            Ok(ComposerRead::Empty) => self.paste().await,
            Ok(observed) if can_replace_composer(&observed) => {
                if matches!(
                    self.attempt.wipe_initial(self.prompt, observed).await,
                    Ok(true)
                ) {
                    self.paste().await
                } else {
                    TerminalWrite::Refused
                }
            }
            _ => TerminalWrite::Refused,
        }
    }

    async fn retry(&self) -> Confirmation {
        let Ok(observed) = self.attempt.read().await else {
            return Confirmation::Halted;
        };
        if observed != ComposerRead::Empty && !holds(&observed, self.prompt) {
            return Confirmation::Halted;
        }
        match self.enter(observed).await {
            TerminalWrite::Refused => return Confirmation::Halted,
            TerminalWrite::Uncertain => return Confirmation::Retry,
            TerminalWrite::Delivered => {}
        }
        match self.confirmation().await {
            Confirmation::Retry => {}
            outcome => return outcome,
        }
        match self.attempt.read().await {
            Ok(ComposerRead::Empty) => {}
            Ok(observed) if holds(&observed, self.prompt) => {
                if !self.drain(observed).await {
                    return Confirmation::Halted;
                }
            }
            _ => return Confirmation::Halted,
        }
        // A write refused here may have lost a race to the admitted hook.
        // Let the next window observe any proof without another immediate write.
        self.paste().await;
        Confirmation::Retry
    }

    async fn run(&self, retry: bool) -> TypedDelivery {
        if self.initial_write().await == TerminalWrite::Refused {
            return TypedDelivery::NotSent;
        }
        if !retry {
            return match self.confirmation().await {
                Confirmation::Confirmed => TypedDelivery::ConfirmedBeforeAgent,
                Confirmation::Halted | Confirmation::Retry => TypedDelivery::SubmittedUnconfirmed,
            };
        }
        for remaining in (0..=RETRIES).rev() {
            match self.confirmation().await {
                Confirmation::Confirmed => return TypedDelivery::ConfirmedBeforeAgent,
                Confirmation::Halted => break,
                Confirmation::Retry if remaining == 0 => break,
                Confirmation::Retry => {}
            }
            match self.retry().await {
                Confirmation::Confirmed => return TypedDelivery::ConfirmedBeforeAgent,
                Confirmation::Halted => {
                    // A new turn can start between the window expiring and the next write check.
                    if matches!(self.attempt.turn().await, Ok(Some(turn)) if turn.generation > self.baseline)
                        && self.confirmation().await == Confirmation::Confirmed
                    {
                        return TypedDelivery::ConfirmedBeforeAgent;
                    }
                    break;
                }
                Confirmation::Retry => {}
            }
        }
        TypedDelivery::SubmittedUnconfirmed
    }
}

fn holds(observed: &ComposerRead, prompt: &str) -> bool {
    matches!(observed, ComposerRead::Held { text: Some(text), .. } if text == prompt)
}

fn can_replace_composer(observed: &ComposerRead) -> bool {
    matches!(
        observed,
        ComposerRead::Draft { .. }
            | ComposerRead::Held { .. }
            | ComposerRead::Blocked(BlockReason::Gap | BlockReason::Interrupt)
    )
}

fn wipe_still_allowed(observed: Option<ComposerRead>, prompt: &str) -> bool {
    observed.is_some_and(|state| {
        state == ComposerRead::Empty || (can_replace_composer(&state) && !holds(&state, prompt))
    })
}

impl<H: ContinuationHost> ContinuationDelivery<H> {
    pub fn new(host: H) -> Self {
        Self { host }
    }
}

impl<H: ContinuationHost> Delivery for ContinuationDelivery<H> {
    fn acknowledge_command<'a>(
        &'a self,
        target: &'a Target,
        command: &'static str,
    ) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async move {
            let Some(attempt) = self.host.acquire(target, None).await? else {
                return Ok(false);
            };
            attempt.acknowledge_command(command).await
        })
    }

    fn submit<'a>(
        &'a self,
        target: &'a Target,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<TypedDelivery>> {
        self.submit_with_retry(target, prompt, target.source != SessionSource::Agy)
    }
}

impl<H: ContinuationHost> ContinuationDelivery<H> {
    pub(crate) fn submit_once<'a>(
        &'a self,
        target: &'a Target,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<TypedDelivery>> {
        self.submit_with_retry(target, prompt, false)
    }

    fn submit_with_retry<'a>(
        &'a self,
        target: &'a Target,
        prompt: &'a str,
        retry: bool,
    ) -> BoxFut<'a, Effect<TypedDelivery>> {
        Box::pin(async move {
            let is_agy = target.source == SessionSource::Agy;
            let turn = match self.host.turn(target).await {
                Ok(Some(turn)) => turn,
                Err(_) if is_agy => return Ok(TypedDelivery::Deferred),
                _ => return Ok(TypedDelivery::NotSent),
            };
            if !turn.writable() {
                return Ok(if is_agy {
                    TypedDelivery::Deferred
                } else {
                    TypedDelivery::NotSent
                });
            }
            let Some(attempt) = self.host.acquire(target, Some(turn.generation)).await? else {
                return Ok(if is_agy {
                    TypedDelivery::Deferred
                } else {
                    TypedDelivery::NotSent
                });
            };
            let receipt = attempt.watch_prompt(prompt).await?;
            let outcome = Submission {
                prompt,
                baseline: turn.generation,
                attempt: attempt.as_ref(),
                receipt: receipt.as_ref(),
            }
            .run(retry)
            .await;
            if is_agy
                && outcome == TypedDelivery::NotSent
                && !matches!(attempt.turn().await, Ok(Some(turn)) if turn.writable())
            {
                return Ok(TypedDelivery::Deferred);
            }
            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests;
