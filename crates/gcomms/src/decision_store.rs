//! The hub-backed [`DecisionStore`]: Python's `LocalCommunicationsStore` decision methods
//! (`src/gobby/storage/communications.py`) over the communications tables. Nothing registers
//! it yet.
//!
//! A decision is an outbound `comms_messages` row whose `metadata_json.callback_state` is
//! absent while it is pending, then `answered` or `superseded`, and whose
//! `metadata_json.callback_generation` (absent reads as 0) names the keyboard Telegram should
//! show. Every write is one guarded `UPDATE ... WHERE id = $id AND
//! COALESCE((metadata_json->>'callback_generation')::int, 0) = $expected ... RETURNING id`,
//! the statements Python runs, so a stale caller changes nothing. Acceptance is one
//! transaction: the answer, the decision's `callback_answer_id` and the asker's mailbox row
//! commit together or not at all.
//!
//! A generation is bound as a PostgreSQL `bigint`; one beyond `i64::MAX` is refused with
//! [`StoreError::Generation`] before any statement runs. A log line carries at most the
//! decision id.
//!
//! The system session that sends each answer's mailbox row is given at construction; Python's
//! `accept_callback_decision` re-ensures it on every call (`ensure_system_session`).

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

use crate::model::CommsMessage;
use crate::store::{self, StoreError};
use crate::telegram_decisions::DecisionStore;

/// The decision methods of the communications store, over the hub pool.
pub struct HubDecisionStore {
    pool: Arc<Pool>,
    system_session_id: Uuid,
}

impl HubDecisionStore {
    /// `system_session_id` is the machine's system session row (Python's
    /// `system_session_id()`), the sender of every decision answer's mailbox row; it must
    /// exist, since `inter_session_messages.from_session` references it.
    pub fn new(pool: Arc<Pool>, system_session_id: Uuid) -> Self {
        Self {
            pool,
            system_session_id,
        }
    }
}

impl DecisionStore for HubDecisionStore {
    /// [`store::get_message`].
    fn get_message(
        &self,
        message_id: Uuid,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move { store::get_message(&self.pool, message_id).await })
    }

    /// [`store::message_by_platform_id`] in the chat `platform_destination`, either direction,
    /// as Python's caller asks it.
    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
        platform_destination: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            store::message_by_platform_id(
                &self.pool,
                channel_name,
                platform_message_id,
                Some(platform_destination),
                None,
            )
            .await
        })
    }

    /// Python's `accept_callback_decision` (`storage/communications.py:673`), in one
    /// transaction:
    ///
    /// 1. `UPDATE comms_messages SET metadata_json = jsonb_set(metadata_json,
    ///    '{callback_state}', '"answered"') WHERE id = $decision AND NOT (metadata_json ?
    ///    'callback_state') AND <generation guard> RETURNING session_id`; no row is `None`.
    /// 2. The asker is `SELECT id, source FROM sessions WHERE id = <session_id>`. With no
    ///    session id, or no such row, the callback alone is inserted
    ///    ([`store::insert_message_in`]) and returned: no stamp, no `callback_answer_id`, no
    ///    mailbox row.
    /// 3. Otherwise the callback is inserted stamped with who consumes it: a `comms` asker
    ///    gets `answer_delivery: "responder"`, `answer_outcome: "pending"`,
    ///    `answer_attempt: 1`; any other asker `answer_delivery: "mailbox"`.
    /// 4. The decision records the persisted answer's id as `callback_answer_id`.
    /// 5. The asker gets one `inter_session_messages` row, as Python's `create_message` writes
    ///    it: id the persisted answer's id, from the system session, priority `normal`,
    ///    message type `telegram_message`, content `Telegram decision {decision_id} was
    ///    answered: {content}`, metadata Python's `_decision_answer_metadata`, `delivered_at`
    ///    null; `ON CONFLICT (id) DO NOTHING`, then an existing row must match column for
    ///    column ([`StoreError::MailboxConflict`]).
    ///
    /// Any failure rolls every step back.
    fn accept_callback_decision<'a>(
        &'a self,
        decision_id: Uuid,
        generation: u64,
        callback: &'a CommsMessage,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            // RED stub: the transaction lands with GREEN.
            let _ = (&self.pool, self.system_session_id, decision_id);
            let _ = (generation, callback);
            Ok(None)
        })
    }

    /// Python's `claim_callback_reissue` (`storage/communications.py:735`): sets
    /// `callback_generation` to `generation + 1` on a pending decision still at `generation`.
    fn claim_callback_reissue(
        &self,
        message_id: Uuid,
        generation: u64,
    ) -> BoxFut<'_, Result<bool, StoreError>> {
        Box::pin(async move {
            // RED stub: the compare-and-set lands with GREEN.
            let _ = (&self.pool, message_id, generation);
            Ok(false)
        })
    }

    /// Python's `stage_callback_edit` (`storage/communications.py:753`): at `generation`, sets
    /// the content and `callback_generation = generation + 1`; a keyboard replaces
    /// `inline_keyboard` on a pending decision only (a closed one is refused), and no
    /// keyboard marks a pending decision `superseded` and keeps a closed one's state.
    fn stage_callback_edit<'a>(
        &'a self,
        message_id: Uuid,
        generation: u64,
        content: &'a str,
        keyboard: Option<&'a Value>,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            // RED stub: the compare-and-set lands with GREEN.
            let _ = (&self.pool, message_id, generation, content, keyboard);
            Ok(false)
        })
    }

    /// Python's `record_platform_message_ids` (`storage/communications.py:795`): sets
    /// `metadata_json.platform_message_ids` to the list, whatever the generation.
    fn record_platform_message_ids(
        &self,
        message_id: Uuid,
        platform_message_ids: Vec<String>,
    ) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async move {
            // RED stub: the write lands with GREEN.
            let _ = (&self.pool, message_id, platform_message_ids);
            Ok(())
        })
    }

    /// Python's `restore_callback_edit` (`storage/communications.py:809`): at
    /// `staged_generation`, restores `previous`'s content and those of `inline_keyboard`,
    /// `callback_state` and `callback_generation` it carries, dropping the ones it lacks.
    fn restore_callback_edit<'a>(
        &'a self,
        previous: &'a CommsMessage,
        staged_generation: u64,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            // RED stub: the compare-and-set lands with GREEN.
            let _ = (&self.pool, previous, staged_generation);
            Ok(false)
        })
    }
}
