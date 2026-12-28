//! The answers to decisions: their one turn each, their statuses, and the retries of both.

use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use super::{Inner, Lease, Owner, Queued, RETRY_DELAYS, Retry, Turn};
use crate::answer_ledger::TurnOutcome;
use crate::model::CommsMessage;
use crate::store::StoreError;

impl Inner {
    /// Runs an answer's one turn, if this responder wins its claim.
    pub(super) async fn run_answer(self: &Arc<Self>, lease: &Lease, message: CommsMessage) {
        let (id, attempt) = (message.id, message.answer_attempt());
        let mut context = match self.admit(&message).await {
            Ok(Some(context)) => context,
            Ok(None) => return self.block(lease, &message).await,
            Err(error) => {
                tracing::warn!(answer = %id, %error, "could not read an answer's channel");
                return self.retry(lease, Retry::Answer(id));
            }
        };
        match self.answers.claim_answer(id, attempt, &lease.epoch).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(answer = %id, attempt, %error, "could not claim an answer");
                return self.retry(lease, Retry::Answer(id));
            }
        }
        match self.state().owed.get_mut(&id) {
            Some(claimed) => *claimed = Some(attempt),
            // The turns were just stopped.
            None => return,
        }
        // The lease may have changed since the claim. The next sweep then puts it in doubt.
        if !lease.capture.is_current() {
            return;
        }
        if attempt > 1 {
            context.message.content = format!(
                "[Retry of a Telegram decision answer, attempt {attempt}. An earlier attempt may \
                 have partly run; check what already happened before repeating actions.]\n{}",
                message.content
            );
        }
        let outcome = match self.run_turn(&lease.capture, context).await {
            Ok(()) => TurnOutcome::Delivered,
            Err(error) => {
                tracing::warn!(
                    answer = %id, attempt, %error, "an answer's turn failed; it may have partly acted"
                );
                TurnOutcome::Failed
            }
        };
        if let Some(settled) = self.settle(id, attempt, outcome).await {
            self.show(lease, &settled).await;
        }
    }

    pub(super) async fn settle(
        &self,
        id: Uuid,
        attempt: i64,
        outcome: TurnOutcome,
    ) -> Option<CommsMessage> {
        self.answers
            .settle_answer(id, attempt, outcome)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(answer = %id, attempt, %error, "could not record how an answer ended");
                None
            })
    }

    async fn block(self: &Arc<Self>, lease: &Lease, message: &CommsMessage) {
        let (id, attempt) = (message.id, message.answer_attempt());
        match self.answers.block_answer(id, attempt).await {
            Ok(Some(blocked)) => {
                tracing::warn!(answer = %id, attempt, "the channel's policy blocked an answer");
                self.show(lease, &blocked).await;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(answer = %id, attempt, %error, "could not block an answer");
                self.retry(lease, Retry::Answer(id));
            }
        }
    }

    /// Queues an answer that the ledger listed as pending, or blocks it.
    async fn route(self: &Arc<Self>, lease: &Lease, message: CommsMessage) {
        let id = message.id;
        let context = match self.admit(&message).await {
            Ok(Some(context)) => context,
            Ok(None) => return self.block(lease, &message).await,
            Err(error) => {
                tracing::warn!(answer = %id, %error, "could not read an answer's channel");
                return self.retry(lease, Retry::Answer(id));
            }
        };
        let turn = Turn {
            message,
            owner: Owner::Answer(lease.clone()),
        };
        let key = (context.channel.id, context.conversation_id);
        if self.enqueue(key, turn) == Queued::Full {
            tracing::info!(answer = %id, "an answer waits for a busy conversation");
            self.retry(lease, Retry::Answer(id));
        }
    }

    /// Routes every answer the ledger lists as pending.
    pub(super) async fn route_pending(self: &Arc<Self>) {
        let lease = {
            let state = self.state();
            state.lease.clone().filter(|_| state.swept)
        };
        // Without a swept lease the answer waits for the recovery that follows the sweep.
        let Some(lease) = lease else { return };
        let work = async {
            match self.answers.list_pending_answers().await {
                Ok(pending) => {
                    for message in pending {
                        self.route(&lease, message).await;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not list the pending answers");
                    self.retry(&lease, Retry::Recovery);
                }
            }
        };
        lease.capture.clone().scope(work).await;
    }

    /// Takes over what earlier leases left. `false` asks for another attempt.
    pub(super) async fn recover(self: &Arc<Self>, lease: &Lease) -> bool {
        let read = async {
            self.answers.sweep_in_doubt_answers(&lease.epoch).await?;
            {
                let mut state = self.state();
                if state.holds(lease) {
                    state.swept = true;
                }
            }
            let unshown = self.answers.list_unshown_statuses().await?;
            Ok::<_, StoreError>((unshown, self.answers.list_pending_answers().await?))
        };
        let (unshown, pending) = match read.await {
            Ok(lists) => lists,
            Err(error) => {
                tracing::warn!(%error, "could not recover the decision answers");
                return false;
            }
        };
        for answer in &unshown {
            self.show(lease, answer).await;
        }
        for message in pending {
            self.route(lease, message).await;
        }
        true
    }

    // ---- statuses ------------------------------------------------------------------------------

    /// Shows an answer's status, if it has one, until it is recorded as shown.
    async fn show(self: &Arc<Self>, lease: &Lease, answer: &CommsMessage) {
        if answer.answer_status_key().is_some() && !self.publish(answer).await {
            self.retry(lease, Retry::Status(answer.id));
        }
    }

    pub(super) async fn publish(&self, answer: &CommsMessage) -> bool {
        if let Err(error) = self.comms.show_status(answer).await {
            tracing::warn!(answer = %answer.id, %error, "could not show an answer's status");
            return false;
        }
        matches!(self.unshown(answer.id).await, Ok(None))
    }

    /// The answer as it is stored now, if its status still has to be shown.
    async fn unshown(&self, id: Uuid) -> Result<Option<CommsMessage>, StoreError> {
        let answer = self.answers.get_answer(id).await?;
        Ok(answer.filter(|answer| {
            answer.answer_status_key().is_some_and(|key| {
                let shown = answer.metadata_json.get("answer_status_shown");
                shown.and_then(Value::as_str) != Some(key.as_str())
            })
        }))
    }

    // ---- retries -------------------------------------------------------------------------------

    /// Tries `what` again after each of [`RETRY_DELAYS`] until it succeeds or the lease ends.
    pub(super) fn retry(self: &Arc<Self>, lease: &Lease, what: Retry) {
        let mut state = self.state();
        if !state.holds(lease) || state.retries.contains_key(&what) {
            return;
        }
        let work = Arc::clone(self).keep_trying(lease.clone(), what);
        let task = tokio::spawn(lease.capture.clone().scope(work));
        state.retries.insert(what, task);
    }

    async fn keep_trying(self: Arc<Self>, lease: Lease, what: Retry) {
        let last = RETRY_DELAYS[RETRY_DELAYS.len() - 1];
        for delay in RETRY_DELAYS.into_iter().chain(std::iter::repeat(last)) {
            tokio::time::sleep(delay).await;
            if !lease.capture.is_current() || self.attempt(&lease, what).await {
                break;
            }
        }
        self.state().retries.remove(&what);
    }

    async fn attempt(self: &Arc<Self>, lease: &Lease, what: Retry) -> bool {
        match what {
            Retry::Recovery => self.recover(lease).await,
            Retry::Status(id) => match self.unshown(id).await {
                Ok(Some(answer)) => self.publish(&answer).await,
                Ok(None) => true,
                Err(_) => false,
            },
            Retry::Answer(id) => {
                match self.pending(id).await {
                    Ok(Some(message)) => self.route(lease, message).await,
                    Ok(None) => return true,
                    Err(_) => return false,
                }
                self.wait_until(|state| !state.owed.contains_key(&id)).await;
                matches!(self.pending(id).await, Ok(None))
            }
        }
    }

    /// The answer, if the ledger still lists it as pending.
    async fn pending(&self, id: Uuid) -> Result<Option<CommsMessage>, StoreError> {
        let pending = self.answers.list_pending_answers().await?;
        Ok(pending.into_iter().find(|answer| answer.id == id))
    }
}
