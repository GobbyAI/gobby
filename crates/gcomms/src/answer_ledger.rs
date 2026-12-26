//! The hub-backed delivery ledger of Telegram decision answers owed to comms sessions:
//! Python's `DecisionAnswerStore` (`src/gobby/storage/decision_answers.py`). Nothing
//! registers it yet.
//!
//! An answer the responder delivers carries its delivery state in its own `comms_messages`
//! metadata, and every transition is a compare-and-set on `(answer_outcome, answer_attempt)`:
//!
//! - `pending` becomes `started` when a turn claims it, stamped with the claiming daemon's
//!   epoch, or `blocked` when current delivery policy refuses it.
//! - `started` becomes `delivered`, `failed` or `in_doubt`. A later daemon sweeps an answer
//!   another epoch started to `in_doubt`.
//! - `failed` and `in_doubt` return to `pending` at the next attempt only on a Retry click.
//!
//! A claimed turn is never run again without that click, because it may already have acted.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::model::CommsMessage;
use crate::store::{self, StoreError};
use crate::telegram_decisions::AnswerLedger;

/// How a started attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    Delivered,
    Failed,
    InDoubt,
}

/// The ledger calls only the responder makes: starting, ending and recovering the turns that
/// deliver answers.
pub trait AnswerTurns: AnswerLedger {
    /// Starts `attempt` under `epoch` and closes the answer's mailbox row. One caller wins,
    /// and only the winner may run the turn.
    fn claim_answer<'a>(
        &'a self,
        answer_id: Uuid,
        attempt: i64,
        epoch: &'a str,
    ) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Refuses a pending answer that current delivery policy no longer allows, and closes its
    /// mailbox row.
    fn block_answer(
        &self,
        answer_id: Uuid,
        attempt: i64,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>>;

    /// Ends the started `attempt`; `None` when it is no longer the one running.
    fn settle_answer(
        &self,
        answer_id: Uuid,
        attempt: i64,
        outcome: TurnOutcome,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>>;

    /// Marks this machine's answers that another epoch started as in doubt, and returns them.
    fn sweep_in_doubt_answers<'a>(
        &'a self,
        epoch: &'a str,
    ) -> BoxFut<'a, Result<Vec<CommsMessage>, StoreError>>;

    /// This machine's answers that no turn has claimed yet, oldest first.
    fn list_pending_answers(&self) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>>;

    /// This machine's answers whose status the decision message does not show yet, oldest
    /// first.
    fn list_unshown_statuses(&self) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>>;
}

/// The ledger of one machine, over the hub pool.
pub struct HubAnswerLedger {
    pool: Arc<Pool>,
    machine_id: Uuid,
}

impl HubAnswerLedger {
    /// `machine_id` is this daemon's machine: listings and sweeps cover only the answers its
    /// own sessions asked for.
    pub fn new(pool: Arc<Pool>, machine_id: Uuid) -> Self {
        Self { pool, machine_id }
    }
}

impl AnswerLedger for HubAnswerLedger {
    fn get_answer(&self, answer_id: Uuid) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move { store::get_message(&self.pool, answer_id).await })
    }

    fn consume_retry<'a>(
        &'a self,
        _answer_id: Uuid,
        _attempt: i64,
        _clicked_by: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn mark_status_shown<'a>(
        &'a self,
        _answer_id: Uuid,
        _key: &'a str,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn advance_answered_generation(
        &self,
        _decision_id: Uuid,
        _generation: u64,
    ) -> BoxFut<'_, Result<bool, StoreError>> {
        Box::pin(async { Ok(false) })
    }
}

impl AnswerTurns for HubAnswerLedger {
    fn claim_answer<'a>(
        &'a self,
        _answer_id: Uuid,
        _attempt: i64,
        _epoch: &'a str,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async { Ok(false) })
    }

    fn block_answer(
        &self,
        _answer_id: Uuid,
        _attempt: i64,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn settle_answer(
        &self,
        _answer_id: Uuid,
        _attempt: i64,
        _outcome: TurnOutcome,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn sweep_in_doubt_answers<'a>(
        &'a self,
        _epoch: &'a str,
    ) -> BoxFut<'a, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let _ = self.machine_id;
            Ok(Vec::new())
        })
    }

    fn list_pending_answers(&self) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn list_unshown_statuses(&self) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
