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
//!
//! One difference from Python: a claim also requires that this machine's session asked. The
//! Retry click does not, because it reaches whichever daemon polls Telegram.

use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::decision_store::{bound, guarded};
use crate::model::CommsMessage;
use crate::store::{self, MESSAGE_COLUMNS, StoreError};
use crate::telegram_decisions::AnswerLedger;
use crate::telegram_press::{Press, permitted};

/// The responder's answers owed to a session of machine `$1` (Python's `_ON_THIS_MACHINE`).
const ON_THIS_MACHINE: &str = "\
SELECT answer.id FROM comms_messages AS answer \
JOIN inter_session_messages AS delivery ON delivery.id = answer.id \
JOIN sessions AS asker ON asker.id = delivery.to_session \
WHERE asker.machine_id = $1 AND answer.metadata_json->>'answer_delivery' = 'responder'";

/// Python's `_close_mailbox_row`: the responder, never a mailbox reader, consumes this row.
/// `gobby_agents::messaging::mailbox::close_delivery_in` makes the same change; a column
/// change updates both.
const CLOSE_MAILBOX_ROW: &str = "\
UPDATE inter_session_messages SET delivered_at = now() \
WHERE id = $1 AND delivered_at IS NULL";

/// Python's `mark_status_shown` statement.
const MARK_SHOWN: &str = "\
UPDATE comms_messages \
SET metadata_json = jsonb_set(metadata_json, '{answer_status_shown}', to_jsonb($2::text)) \
WHERE id = $1";

/// Python's `advance_answered_generation` statement, the next generation computed from the
/// matched stored value.
const ADVANCE: &str = "\
UPDATE comms_messages \
SET metadata_json = jsonb_set(\
        metadata_json, '{callback_generation}', \
        to_jsonb(COALESCE((metadata_json->>'callback_generation')::int, 0) + 1)\
    ) \
WHERE id = $1 \
  AND metadata_json->>'callback_state' = 'answered' \
  AND COALESCE((metadata_json->>'callback_generation')::int, 0) = $2::bigint \
RETURNING id";

/// How a started attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    Delivered,
    Failed,
    InDoubt,
}

impl TurnOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::InDoubt => "in_doubt",
        }
    }
}

/// The ledger calls only the responder makes: starting, ending and recovering the turns that
/// deliver answers.
pub trait AnswerTurns: AnswerLedger {
    /// Starts `attempt` under `epoch` and closes the answer's mailbox row. One caller wins,
    /// and only the winner may run the turn. An answer owed to another machine's session is
    /// never claimed.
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
    press: Option<Press>,
}

impl HubAnswerLedger {
    /// `machine_id` is this daemon's machine: claims, listings and sweeps cover only the
    /// answers its own sessions asked for.
    pub fn new(pool: Arc<Pool>, machine_id: Uuid) -> Self {
        Self {
            pool,
            machine_id,
            press: None,
        }
    }

    /// The ledger as one press uses it: it retries an answer or reissues its button only while
    /// the press is allowed, checked in the transaction that writes.
    pub fn for_press(self, press: Press) -> Self {
        Self {
            press: Some(press),
            ..self
        }
    }

    /// This machine's answers in one of `outcomes`, oldest first.
    async fn list(&self, outcomes: &[&str]) -> Result<Vec<CommsMessage>, StoreError> {
        let client = self.pool.get().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT {MESSAGE_COLUMNS} FROM comms_messages \
                     WHERE id IN ({ON_THIS_MACHINE}) \
                       AND metadata_json->>'answer_outcome' = ANY($2) \
                     ORDER BY created_at, id"
                ),
                &[&self.machine_id, &outcomes],
            )
            .await?;
        rows.iter().map(store::message).collect()
    }
}

/// Python's `_transition`: merges `changes` into the answer while it is at `attempt` in one of
/// `from`, and owed to a session of `machine` when one is given.
async fn transition(
    tx: &Transaction<'_>,
    machine: Option<Uuid>,
    answer_id: Uuid,
    attempt: i64,
    from: &[&str],
    changes: &Value,
) -> Result<Option<CommsMessage>, StoreError> {
    let row = tx
        .query_opt(
            &format!(
                "UPDATE comms_messages SET metadata_json = metadata_json || $2::jsonb \
                 WHERE id = $3 \
                   AND metadata_json->>'answer_outcome' = ANY($4) \
                   AND (metadata_json->>'answer_attempt')::int = $5::bigint \
                   AND ($1::uuid IS NULL OR id IN ({ON_THIS_MACHINE})) \
                 RETURNING {MESSAGE_COLUMNS}"
            ),
            &[&machine, changes, &answer_id, &from, &attempt],
        )
        .await?;
    row.as_ref().map(store::message).transpose()
}

impl AnswerLedger for HubAnswerLedger {
    fn get_answer(&self, answer_id: Uuid) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move { store::get_message(&self.pool, answer_id).await })
    }

    fn consume_retry<'a>(
        &'a self,
        answer_id: Uuid,
        attempt: i64,
        clicked_by: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let changes = json!({
                "answer_outcome": "pending",
                "answer_attempt": attempt.saturating_add(1),
                "answer_retry_clicked_by": clicked_by,
            });
            self.pool
                .transaction(None, async |tx| {
                    if !permitted(self.press.as_ref(), tx).await? {
                        return Ok(None);
                    }
                    let from = ["failed", "in_doubt"];
                    transition(tx, None, answer_id, attempt, &from, &changes).await
                })
                .await
        })
    }

    fn mark_status_shown<'a>(
        &'a self,
        answer_id: Uuid,
        key: &'a str,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| {
                    tx.execute(MARK_SHOWN, &[&answer_id, &key]).await?;
                    Ok(())
                })
                .await
        })
    }

    fn advance_answered_generation(
        &self,
        decision_id: Uuid,
        generation: u64,
    ) -> BoxFut<'_, Result<bool, StoreError>> {
        Box::pin(async move {
            let generation = bound(decision_id, generation)?;
            let press = self.press.as_ref();
            guarded(&self.pool, press, ADVANCE, &[&decision_id, &generation]).await
        })
    }
}

impl AnswerTurns for HubAnswerLedger {
    fn claim_answer<'a>(
        &'a self,
        answer_id: Uuid,
        attempt: i64,
        epoch: &'a str,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let machine = Some(self.machine_id);
            let changes = json!({"answer_outcome": "started", "answer_epoch": epoch});
            self.pool
                .transaction(None, async |tx| {
                    let claimed =
                        transition(tx, machine, answer_id, attempt, &["pending"], &changes).await?;
                    if claimed.is_some() {
                        tx.execute(CLOSE_MAILBOX_ROW, &[&answer_id]).await?;
                    }
                    Ok(claimed.is_some())
                })
                .await
        })
    }

    fn block_answer(
        &self,
        answer_id: Uuid,
        attempt: i64,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let changes = json!({"answer_outcome": "blocked"});
            self.pool
                .transaction(None, async |tx| {
                    let blocked =
                        transition(tx, None, answer_id, attempt, &["pending"], &changes).await?;
                    if blocked.is_some() {
                        tx.execute(CLOSE_MAILBOX_ROW, &[&answer_id]).await?;
                    }
                    Ok(blocked)
                })
                .await
        })
    }

    fn settle_answer(
        &self,
        answer_id: Uuid,
        attempt: i64,
        outcome: TurnOutcome,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let changes = json!({"answer_outcome": outcome.as_str()});
            self.pool
                .transaction(None, async |tx| {
                    transition(tx, None, answer_id, attempt, &["started"], &changes).await
                })
                .await
        })
    }

    fn sweep_in_doubt_answers<'a>(
        &'a self,
        epoch: &'a str,
    ) -> BoxFut<'a, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| {
                    let rows = tx
                        .query(
                            &format!(
                                "UPDATE comms_messages \
                                 SET metadata_json = metadata_json \
                                     || '{{\"answer_outcome\": \"in_doubt\"}}'::jsonb \
                                 WHERE id IN ({ON_THIS_MACHINE}) \
                                   AND metadata_json->>'answer_outcome' = 'started' \
                                   AND metadata_json->>'answer_epoch' IS DISTINCT FROM $2 \
                                 RETURNING {MESSAGE_COLUMNS}"
                            ),
                            &[&self.machine_id, &epoch],
                        )
                        .await?;
                    rows.iter().map(store::message).collect()
                })
                .await
        })
    }

    fn list_pending_answers(&self) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(self.list(&["pending"]))
    }

    fn list_unshown_statuses(&self) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let mut answers = self
                .list(&["pending", "delivered", "failed", "in_doubt", "blocked"])
                .await?;
            answers.retain(|answer| {
                let shown = answer.metadata_json.get("answer_status_shown");
                answer
                    .answer_status_key()
                    .is_some_and(|key| shown.and_then(Value::as_str) != Some(key.as_str()))
            });
            Ok(answers)
        })
    }
}
