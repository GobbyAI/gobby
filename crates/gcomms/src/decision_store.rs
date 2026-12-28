//! The hub-backed [`DecisionStore`]: Python's `LocalCommunicationsStore` decision methods
//! (`src/gobby/storage/communications.py`) over the communications tables. Nothing registers
//! it yet.
//!
//! A decision is an outbound `comms_messages` row whose `metadata_json.callback_state` is
//! absent while it is pending, then `answered` or `superseded`, and whose
//! `metadata_json.callback_generation` (absent reads as 0) names the keyboard Telegram should
//! show. Every write is one guarded `UPDATE ... WHERE id = $id AND
//! COALESCE((metadata_json->>'callback_generation')::int, 0) = $expected ... RETURNING`, the
//! statements Python runs, with the state guard in the same statement, so a stale caller
//! changes nothing. Each write runs in a pool transaction, as Python's runs in
//! `db.transaction()`. Acceptance is one transaction: the answer, the decision's
//! `callback_answer_id` and the asker's mailbox row commit together or not at all.
//!
//! A generation is bound as a PostgreSQL `bigint`; one beyond `i64::MAX` is refused with
//! [`StoreError::Generation`] before any statement runs. The stored generation keeps Python's
//! `::int` cast, and `generation + 1` is computed in `int4` from the stored value the guard
//! has just matched, so it is never stored beyond `int4`: at `i32::MAX` PostgreSQL refuses
//! the addition and the write fails, as Python's `%s::int + 1` does. Nothing here logs.
//!
//! The system session that sends each answer's mailbox row is given at construction; Python's
//! `accept_callback_decision` re-ensures it on every call (`ensure_system_session`).

use std::sync::Arc;

use chrono::Utc;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::model::CommsMessage;
use crate::store::{self, StoreError};
use crate::telegram_decisions::DecisionStore;
use crate::telegram_press::{Press, permitted};

/// Python's answer mark (`storage/communications.py:691-696`): a pending decision at the
/// expected generation becomes `answered`, returning its asking session.
const ACCEPT_MARK: &str = "\
UPDATE comms_messages \
SET metadata_json = jsonb_set(metadata_json, '{callback_state}', '\"answered\"') \
WHERE id = $1 \
  AND NOT (metadata_json ? 'callback_state') \
  AND COALESCE((metadata_json->>'callback_generation')::int, 0) = $2::bigint \
RETURNING session_id";

/// Python's asker read.
const ASKER: &str = "SELECT id, source FROM sessions WHERE id = $1";

/// Python's `callback_answer_id` write (`storage/communications.py:719-722`).
const RECORD_ANSWER: &str = "\
UPDATE comms_messages \
SET metadata_json = jsonb_set(metadata_json, '{callback_answer_id}', to_jsonb($1::text)) \
WHERE id = $2";

/// Python's `create_message` insert (`storage/inter_session_messages.py:178-183`).
/// `crates/gagents/src/messaging/mailbox.rs` (`insert_in`) is the other native writer of this
/// table; a column change updates both.
const MAILBOX_INSERT: &str = "\
INSERT INTO inter_session_messages \
    (id, from_session, to_session, content, priority, sent_at, message_type, metadata_json) \
VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
ON CONFLICT (id) DO NOTHING \
RETURNING id";

/// The columns `create_message` compares when its insert was skipped.
const MAILBOX_EXISTING: &str = "\
SELECT from_session, to_session, content, priority, message_type, metadata_json \
FROM inter_session_messages WHERE id = $1";

const MAILBOX_PRIORITY: &str = "normal";
const MAILBOX_MESSAGE_TYPE: &str = "telegram_message";

/// Python's `claim_callback_reissue` statement (`storage/communications.py:740-747`), the
/// next generation computed from the matched stored value.
const CLAIM: &str = "\
UPDATE comms_messages \
SET metadata_json = jsonb_set(\
        metadata_json, '{callback_generation}', \
        to_jsonb(COALESCE((metadata_json->>'callback_generation')::int, 0) + 1)\
    ) \
WHERE id = $1 \
  AND NOT (metadata_json ? 'callback_state') \
  AND COALESCE((metadata_json->>'callback_generation')::int, 0) = $2::bigint \
RETURNING id";

/// Python's `stage_callback_edit` statement (`storage/communications.py:770-781`), the next
/// generation computed from the matched stored value.
const STAGE: &str = "\
UPDATE comms_messages \
SET content = $1, \
    metadata_json = CASE \
        WHEN $2::jsonb IS NOT NULL THEN \
            metadata_json || jsonb_build_object('inline_keyboard', $2::jsonb) \
        WHEN metadata_json ? 'callback_state' THEN metadata_json \
        ELSE metadata_json || '{\"callback_state\": \"superseded\"}'::jsonb \
    END || jsonb_build_object(\
        'callback_generation', \
        COALESCE((metadata_json->>'callback_generation')::int, 0) + 1\
    ) \
WHERE id = $3 \
  AND COALESCE((metadata_json->>'callback_generation')::int, 0) = $4::bigint \
  AND ($2::jsonb IS NULL OR NOT metadata_json ? 'callback_state') \
RETURNING id";

/// Python's `record_platform_message_ids` statement (`storage/communications.py:800-804`).
const RECORD_PLATFORM_IDS: &str = "\
UPDATE comms_messages \
SET metadata_json = jsonb_set(metadata_json, '{platform_message_ids}', $1::jsonb) \
WHERE id = $2";

/// Python's `restore_callback_edit` statement (`storage/communications.py:819-827`).
const RESTORE: &str = "\
UPDATE comms_messages \
SET content = $1, \
    metadata_json = (\
        metadata_json - 'inline_keyboard' - 'callback_state' - 'callback_generation'\
    ) || $2::jsonb \
WHERE id = $3 \
  AND COALESCE((metadata_json->>'callback_generation')::int, 0) = $4::bigint \
RETURNING id";

/// The decision keys a restore puts back from the earlier row.
const RESTORED_KEYS: [&str; 3] = ["inline_keyboard", "callback_state", "callback_generation"];

/// The decision methods of the communications store, over the hub pool.
pub struct HubDecisionStore {
    pool: Arc<Pool>,
    system_session_id: Uuid,
    press: Option<Press>,
}

impl HubDecisionStore {
    /// `system_session_id` is the machine's system session row (Python's
    /// `system_session_id()`), the sender of every decision answer's mailbox row; it must
    /// exist, since `inter_session_messages.from_session` references it.
    pub fn new(pool: Arc<Pool>, system_session_id: Uuid) -> Self {
        Self {
            pool,
            system_session_id,
            press: None,
        }
    }

    /// The store as one press uses it: it answers or reissues a decision only while the press
    /// is allowed, checked in the transaction that writes.
    pub fn for_press(self, press: Press) -> Self {
        Self {
            press: Some(press),
            ..self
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
    ///    `answer_attempt: 1`; any other asker `answer_delivery: "mailbox"`. A platform
    ///    duplicate already stored is the persisted answer, as it is in Python.
    /// 4. The decision records the persisted answer's id as `callback_answer_id`.
    /// 5. The asker gets one `inter_session_messages` row, as Python's `create_message` writes
    ///    it: id the persisted answer's id, from the system session, to the asker row step 2
    ///    read, priority `normal`, message type `telegram_message`, content `Telegram decision
    ///    {decision_id} was answered: {content}`, metadata Python's
    ///    `_decision_answer_metadata` of the persisted answer, `delivered_at` null; `ON
    ///    CONFLICT (id) DO NOTHING`, then an existing row must match column for column
    ///    ([`StoreError::MailboxConflict`]).
    ///
    /// Any failure rolls every step back. Before step 1, a callback not bound to this
    /// decision alone is refused with `None`, writing nothing: its `callback_decision_id`
    /// must name `decision_id`, and it must carry no `callback_answer_id`.
    fn accept_callback_decision<'a>(
        &'a self,
        decision_id: Uuid,
        generation: u64,
        callback: &'a CommsMessage,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let expected = bound(decision_id, generation)?;
            if !bound_to_decision(callback, decision_id) {
                return Ok(None);
            }
            let system_session_id = self.system_session_id;
            self.pool
                .transaction(None, async |tx| {
                    if !permitted(self.press.as_ref(), tx).await? {
                        return Ok(None);
                    }
                    accept_in(tx, decision_id, expected, callback, system_session_id).await
                })
                .await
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
            let expected = bound(message_id, generation)?;
            let press = self.press.as_ref();
            guarded(&self.pool, press, CLAIM, &[&message_id, &expected]).await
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
            let expected = bound(message_id, generation)?;
            guarded(
                &self.pool,
                None,
                STAGE,
                &[&content, &keyboard, &message_id, &expected],
            )
            .await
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
            let ids = Value::from(platform_message_ids);
            self.pool
                .transaction(None, async |tx| {
                    tx.execute(RECORD_PLATFORM_IDS, &[&ids, &message_id])
                        .await?;
                    Ok::<(), StoreError>(())
                })
                .await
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
            let expected = bound(previous.id, staged_generation)?;
            let restored: Map<String, Value> = RESTORED_KEYS
                .iter()
                .filter_map(|key| {
                    previous
                        .metadata_json
                        .get(*key)
                        .map(|value| ((*key).to_owned(), value.clone()))
                })
                .collect();
            let restored = Value::Object(restored);
            guarded(
                &self.pool,
                None,
                RESTORE,
                &[&previous.content, &restored, &previous.id, &expected],
            )
            .await
        })
    }
}

/// `generation` as the `bigint` it is bound as, or [`StoreError::Generation`] naming the
/// decision when it does not fit; checked before any statement.
pub(crate) fn bound(decision_id: Uuid, generation: u64) -> Result<i64, StoreError> {
    i64::try_from(generation).map_err(|_| StoreError::Generation(decision_id))
}

/// Whether `callback` answers `decision_id` alone: its `callback_decision_id` (which only
/// settlement writes) names that decision, and it carries no `callback_answer_id`, a key only
/// a decision row holds.
fn bound_to_decision(callback: &CommsMessage, decision_id: Uuid) -> bool {
    let metadata = &callback.metadata_json;
    let names_decision = metadata
        .get("callback_decision_id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        == Some(decision_id);
    names_decision && metadata.get("callback_answer_id").is_none()
}

/// One guarded statement ending `RETURNING id` in its own transaction; whether it matched. A
/// press no longer allowed matches nothing.
pub(crate) async fn guarded(
    pool: &Pool,
    press: Option<&Press>,
    statement: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<bool, StoreError> {
    pool.transaction(None, async |tx| {
        if !permitted(press, tx).await? {
            return Ok(false);
        }
        let row = tx.query_opt(statement, params).await?;
        Ok::<bool, StoreError>(row.is_some())
    })
    .await
}

/// The statements of an acceptance, in the caller's transaction (steps 1-5 of
/// [`HubDecisionStore::accept_callback_decision`]).
async fn accept_in(
    tx: &Transaction<'_>,
    decision_id: Uuid,
    expected: i64,
    callback: &CommsMessage,
    system_session_id: Uuid,
) -> Result<Option<CommsMessage>, StoreError> {
    let Some(marked) = tx
        .query_opt(ACCEPT_MARK, &[&decision_id, &expected])
        .await?
    else {
        return Ok(None);
    };
    let session_id: Option<Uuid> = marked.try_get("session_id")?;
    let asker = match session_id {
        Some(session_id) => tx.query_opt(ASKER, &[&session_id]).await?,
        None => None,
    };
    let Some(asker) = asker else {
        let (persisted, _) = store::insert_message_in(tx, callback).await?;
        return Ok(Some(persisted));
    };
    let asker_id: Uuid = asker.try_get("id")?;
    let source: Option<&str> = asker.try_get("source")?;

    let mut metadata = match &callback.metadata_json {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    if source == Some("comms") {
        metadata.insert("answer_delivery".to_owned(), Value::from("responder"));
        metadata.insert("answer_outcome".to_owned(), Value::from("pending"));
        metadata.insert("answer_attempt".to_owned(), Value::from(1));
    } else {
        metadata.insert("answer_delivery".to_owned(), Value::from("mailbox"));
    }
    let answer = CommsMessage {
        metadata_json: Value::Object(metadata),
        ..callback.clone()
    };
    let (persisted, _) = store::insert_message_in(tx, &answer).await?;

    let answer_id = persisted.id.to_string();
    tx.execute(RECORD_ANSWER, &[&answer_id, &decision_id])
        .await?;

    let content = format!(
        "Telegram decision {decision_id} was answered: {}",
        persisted.content
    );
    let mailbox_metadata = answer_metadata(decision_id, &persisted);
    insert_mailbox(
        tx,
        persisted.id,
        system_session_id,
        asker_id,
        &content,
        &mailbox_metadata,
    )
    .await?;
    Ok(Some(persisted))
}

/// Python's `create_message` for a decision answer: insert the row, or accept the row
/// already holding `id` only when it matches column for column (Python's idempotency check,
/// metadata compared as JSON values, which is what its canonical text compares).
async fn insert_mailbox(
    tx: &Transaction<'_>,
    id: Uuid,
    from_session: Uuid,
    to_session: Uuid,
    content: &str,
    metadata: &Value,
) -> Result<(), StoreError> {
    let sent_at = Utc::now();
    let inserted = tx
        .query_opt(
            MAILBOX_INSERT,
            &[
                &id,
                &from_session,
                &to_session,
                &content,
                &MAILBOX_PRIORITY,
                &sent_at,
                &MAILBOX_MESSAGE_TYPE,
                metadata,
            ],
        )
        .await?;
    if inserted.is_some() {
        return Ok(());
    }
    let Some(existing) = tx.query_opt(MAILBOX_EXISTING, &[&id]).await? else {
        return Err(StoreError::MailboxConflict);
    };
    let same = existing.try_get::<_, Uuid>("from_session")? == from_session
        && existing.try_get::<_, Uuid>("to_session")? == to_session
        && existing.try_get::<_, &str>("content")? == content
        && existing.try_get::<_, &str>("priority")? == MAILBOX_PRIORITY
        && existing.try_get::<_, &str>("message_type")? == MAILBOX_MESSAGE_TYPE
        && existing
            .try_get::<_, Option<Value>>("metadata_json")?
            .as_ref()
            == Some(metadata);
    if same {
        Ok(())
    } else {
        Err(StoreError::MailboxConflict)
    }
}

/// Python's `_decision_answer_metadata` (`storage/communications.py:906`): who clicked what,
/// on which decision. Only a mailbox-read answer requests a wake, read off the persisted
/// row's own `answer_delivery`.
fn answer_metadata(decision_id: Uuid, answer: &CommsMessage) -> Value {
    let field = |key: &str| {
        answer
            .metadata_json
            .get(key)
            .cloned()
            .unwrap_or(Value::Null)
    };
    let wake_requested = answer
        .metadata_json
        .get("answer_delivery")
        .and_then(Value::as_str)
        == Some("mailbox");
    let identity_id = answer
        .identity_id
        .map_or(Value::Null, |id| Value::from(id.to_string()));
    let entries = [
        ("wake_requested", Value::from(wake_requested)),
        ("comms_decision_id", Value::from(decision_id.to_string())),
        ("comms_answer_id", Value::from(answer.id.to_string())),
        (
            "comms_channel_id",
            Value::from(answer.channel_id.to_string()),
        ),
        ("comms_identity_id", identity_id),
        ("sender", field("external_user_id")),
        ("sender_username", field("external_username")),
        ("telegram_chat_id", field("chat_id")),
        ("callback_data", field("callback_value")),
    ];
    Value::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}
