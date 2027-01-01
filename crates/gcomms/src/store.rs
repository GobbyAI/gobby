//! Hub access to the communications tables. Each native write sets the columns Python's
//! matching statement sets, so Python reads the row as its own (D19): an identity's session
//! link here, and a message insert inside a caller's transaction ([`insert_message_in`]).

use gobby_core::postgres_pool::{Pool, PoolError, Transaction, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::attachment_send::operator::OperatorIdentity;
use crate::attachments::TranscriptPoint;
use crate::inbound::files::StoredInboundAttachment;
use crate::inbound::{InboundIdentity, OperatorQuestionClaim, insert_with_attachments};
use crate::inbound_access::allowed_senders;
use crate::model::{ChannelConfig, CommsIdentity, CommsMessage, Direction, without_sink_metadata};
use crate::telegram_actions::StoredAttachment;

/// The filters and page of a message list, as Python's `list_messages` takes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageQuery {
    pub channel_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub direction: Option<Direction>,
    pub limit: i64,
    pub offset: i64,
}

impl Default for MessageQuery {
    /// Python's defaults: no filter, 50 rows from the first.
    fn default() -> Self {
        Self {
            channel_id: None,
            session_id: None,
            direction: None,
            limit: 50,
            offset: 0,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error("could not query the communications tables")]
    Read(#[from] tokio_postgres::Error),
    /// A stored direction outside `comms_messages_direction_check`.
    #[error("a communications message has an unknown direction")]
    Direction,
    #[error("could not encode an operator question claim")]
    QuestionClaim(#[source] serde_json::Error),
    /// A statement inside a transaction failed, or its commit did; the transaction is rolled
    /// back.
    #[error(transparent)]
    Transaction(#[from] TransactionError),
    /// A message insert neither wrote a row nor found the platform duplicate it yielded to
    /// (Python's `RuntimeError("Failed to create communications message")`).
    #[error("Failed to create communications message")]
    Insert,
    /// A decision's callback generation does not fit the stored integer range; nothing is
    /// written.
    #[error("decision {0} has a callback generation beyond the stored range")]
    Generation(Uuid),
    /// A decision answer's mailbox row id is already taken by a row with other columns
    /// (Python's `create_message` idempotency `ValueError`), or that row vanished between
    /// the skipped insert and its read.
    #[error("a decision answer's mailbox row conflicts with an existing message")]
    MailboxConflict,
}

/// The id of the channel named `name`, as Python's `get_channel_by_name` finds it
/// (`comms_channels_name_key` makes the name unique).
pub async fn channel_id_by_name(pool: &Pool, name: &str) -> Result<Option<Uuid>, StoreError> {
    let client = pool.get().await?;
    let row = client
        .query_opt("SELECT id FROM comms_channels WHERE name = $1", &[&name])
        .await?;
    Ok(row.map(|row| row.try_get("id")).transpose()?)
}

/// The columns [`channel`] reads.
pub const CHANNEL_COLUMNS: &str = "id, channel_type, name, enabled, config_json, webhook_secret";

/// Bind the first Telegram sender without replacing another writer's channel settings.
pub async fn bind_first_sender(
    pool: &Pool,
    channel_id: Uuid,
    sender: &str,
) -> Result<(), StoreError> {
    let allow_from = serde_json::json!([sender]);
    pool.transaction(None, async |tx| {
        let row = tx.query_opt(
            "SELECT config_json FROM comms_channels WHERE id = $1 AND enabled AND channel_type = 'telegram' FOR UPDATE",
            &[&channel_id],
        ).await?.ok_or(StoreError::Insert)?;
        let config: Value = row.try_get("config_json")?;
        let allowed = allowed_senders(config.as_object().ok_or(StoreError::Insert)?);
        if allowed.is_empty() {
            tx.execute(
                "UPDATE comms_channels SET config_json = jsonb_set(config_json, '{allow_from}', $2), updated_at = now() WHERE id = $1",
                &[&channel_id, &allow_from],
            ).await?;
        } else if !allowed.contains(sender) && !allowed.contains("*") {
            return Err(StoreError::Insert);
        }
        Ok(())
    }).await
}

/// The channel named `name`, as Python's `get_channel_by_name` reads it.
pub async fn channel_by_name(pool: &Pool, name: &str) -> Result<Option<ChannelConfig>, StoreError> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            &format!("SELECT {CHANNEL_COLUMNS} FROM comms_channels WHERE name = $1"),
            &[&name],
        )
        .await?;
    row.as_ref().map(channel).transpose()
}

/// Every channel, or only the enabled ones, as Python's `list_channels` reads them, in no
/// stated order: Python's statement has no `ORDER BY`.
pub async fn list_channels(
    pool: &Pool,
    enabled_only: bool,
) -> Result<Vec<ChannelConfig>, StoreError> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT {CHANNEL_COLUMNS} FROM comms_channels \
                 WHERE NOT $1 OR enabled IS TRUE"
            ),
            &[&enabled_only],
        )
        .await?;
    rows.iter().map(channel).collect()
}

/// The channel `id` as `tx` sees it. With `hold`, nobody changes the row until `tx` ends.
pub(crate) async fn channel_in(
    tx: &Transaction<'_>,
    id: Uuid,
    hold: bool,
) -> Result<Option<ChannelConfig>, StoreError> {
    let lock = if hold { " FOR SHARE" } else { "" };
    let statement = format!("SELECT {CHANNEL_COLUMNS} FROM comms_channels WHERE id = $1{lock}");
    let row = tx.query_opt(&statement, &[&id]).await?;
    row.as_ref().map(channel).transpose()
}

/// The channel of a row with [`CHANNEL_COLUMNS`].
pub fn channel(row: &tokio_postgres::Row) -> Result<ChannelConfig, StoreError> {
    let config: Value = row.try_get("config_json")?;
    Ok(ChannelConfig {
        id: row.try_get("id")?,
        channel_type: row.try_get("channel_type")?,
        name: row.try_get("name")?,
        enabled: row.try_get::<_, Option<bool>>("enabled")?.unwrap_or(false),
        config_json: match config {
            Value::Object(map) => map,
            _ => Map::new(),
        },
        webhook_secret: row.try_get("webhook_secret")?,
    })
}

/// The id of the identity `external_user_id` holds on `channel_id`, as Python's
/// `get_identity_by_external` finds it.
pub async fn identity_id_by_external(
    pool: &Pool,
    channel_id: Uuid,
    external_user_id: &str,
) -> Result<Option<Uuid>, StoreError> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT id FROM comms_identities WHERE channel_id = $1 AND external_user_id = $2",
            &[&channel_id, &external_user_id],
        )
        .await?;
    Ok(row.map(|row| row.try_get("id")).transpose()?)
}

/// The linked identity and metadata used to find the enrolled operator's DM.
pub async fn operator_identity(
    pool: &Pool,
    channel_id: Uuid,
    external_user_id: &str,
) -> Result<Option<OperatorIdentity>, StoreError> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT id, metadata_json FROM comms_identities \
             WHERE channel_id = $1 AND external_user_id = $2",
            &[&channel_id, &external_user_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let Value::Object(metadata) = row.try_get("metadata_json")? else {
        return Ok(None);
    };
    Ok(Some(OperatorIdentity {
        id: row.try_get("id")?,
        metadata,
    }))
}

/// The identities on `channel_id`, or every identity, in no stated order: Python's
/// `list_identities` statement has no `ORDER BY`.
pub async fn list_identities(
    pool: &Pool,
    channel_id: Option<Uuid>,
) -> Result<Vec<CommsIdentity>, StoreError> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id, channel_id, external_user_id, external_username, session_id \
             FROM comms_identities WHERE ($1::uuid IS NULL OR channel_id = $1)",
            &[&channel_id],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(CommsIdentity {
                id: row.try_get("id")?,
                channel_id: row.try_get("channel_id")?,
                external_user_id: row.try_get("external_user_id")?,
                external_username: row.try_get("external_username")?,
                session_id: row.try_get("session_id")?,
            })
        })
        .collect()
}

/// Fetch an identity and its adapter metadata by the same key as the inbound upsert.
pub async fn inbound_identity(
    pool: &Pool,
    channel_id: Uuid,
    sender: &str,
) -> Result<Option<InboundIdentity>, StoreError> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT id, channel_id, external_user_id, external_username, session_id, metadata_json \
         FROM comms_identities WHERE channel_id = $1 AND external_user_id = $2",
            &[&channel_id, &sender],
        )
        .await?;
    row.map(|row| {
        let metadata: Value = row.try_get("metadata_json")?;
        Ok(InboundIdentity {
            identity: CommsIdentity {
                id: row.try_get("id")?,
                channel_id: row.try_get("channel_id")?,
                external_user_id: row.try_get("external_user_id")?,
                external_username: row.try_get("external_username")?,
                session_id: row.try_get("session_id")?,
            },
            metadata: metadata.as_object().cloned().ok_or(StoreError::Insert)?,
        })
    })
    .transpose()
}

/// Merge a metadata patch and retain the independent DM session link for scoped messages.
pub async fn upsert_inbound_identity(
    pool: &Pool,
    inbound: InboundIdentity,
    link_session: bool,
) -> Result<Uuid, StoreError> {
    let identity = inbound.identity;
    let metadata = Value::Object(inbound.metadata);
    let session = if link_session {
        identity.session_id
    } else {
        None
    };
    pool.transaction(None, async |tx| {
        let row = tx.query_one(
            "INSERT INTO comms_identities (id, channel_id, external_user_id, external_username, session_id, metadata_json) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (channel_id, external_user_id) DO UPDATE SET \
             external_username = COALESCE(EXCLUDED.external_username, comms_identities.external_username), \
             session_id = CASE WHEN $7 THEN EXCLUDED.session_id ELSE comms_identities.session_id END, \
             metadata_json = comms_identities.metadata_json || EXCLUDED.metadata_json, updated_at = now() \
             RETURNING id",
            &[&identity.id, &identity.channel_id, &identity.external_user_id, &identity.external_username, &session, &metadata, &link_session],
        ).await?;
        Ok(row.try_get("id")?)
    }).await
}

/// Link the identity `identity_id` to `session_id`, or unlink it with `None`, as Python's
/// `update_identity_session` does: the row changes only when the link does. `identity_id` is
/// the caller's text, cast by the server as Python's driver leaves it to.
pub async fn set_identity_session(
    pool: &Pool,
    identity_id: &str,
    session_id: Option<Uuid>,
) -> Result<(), StoreError> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE comms_identities SET session_id = $1, updated_at = now() \
             WHERE id = $2::text::uuid AND session_id IS DISTINCT FROM $1",
            &[&session_id, &identity_id],
        )
        .await?;
        Ok(())
    })
    .await
}

/// Change one target key in the existing Python-compatible JSON map, and its transcript start
/// with it. The start `$4` is stored with the time of this write; without one, a stored start
/// stays only while its target does.
const SET_TELEGRAM_AGENT_TARGET: &str = "\
UPDATE comms_channels \
SET config_json = jsonb_set(\
        config_json, '{telegram_agent_targets}', \
        CASE WHEN $3::text IS NULL THEN \
            COALESCE(config_json->'telegram_agent_targets', '{}'::jsonb) - $2::text \
        ELSE COALESCE(config_json->'telegram_agent_targets', '{}'::jsonb) \
            || jsonb_build_object($2::text, $3::text) END, \
        true\
    ) || CASE \
        WHEN $4::jsonb IS NOT NULL THEN jsonb_build_object('telegram_agent_target_starts', \
            CASE jsonb_typeof(config_json->'telegram_agent_target_starts') WHEN 'object' \
                THEN config_json->'telegram_agent_target_starts' ELSE '{}'::jsonb END \
            || jsonb_build_object(\
                $2::text, $4::jsonb || jsonb_build_object('attached_at', now()))) \
        WHEN jsonb_typeof(config_json->'telegram_agent_target_starts') = 'object' \
            AND config_json->'telegram_agent_targets'->>$2::text IS DISTINCT FROM $3::text \
            THEN jsonb_build_object('telegram_agent_target_starts', \
                (config_json->'telegram_agent_target_starts') - $2::text) \
        ELSE '{}'::jsonb END, \
    updated_at = now() \
WHERE id = $1 AND enabled AND channel_type = 'telegram' \
RETURNING config_json->'telegram_agent_targets'";

/// Mutate one durable Telegram target and retire the displaced queue in the same transaction.
/// The named sessions also cover local dispositions such as an incoming holder's old queue.
/// A `start` is stored with its target; `None` keeps the stored one only for the same target.
/// Returns the committed targets for the active overlay.
pub async fn set_telegram_agent_target(
    pool: &Pool,
    channel_id: Uuid,
    conversation_id: &str,
    session_id: Option<Uuid>,
    start: Option<TranscriptPoint>,
    retire_sessions: &[Uuid],
) -> Result<Value, StoreError> {
    let target = session_id.map(|id| id.to_string());
    let start = session_id
        .zip(start)
        .map(|(session, point)| start_entry(session, point));
    pool.fenced_transaction(None, async |tx| {
        let locked = tx
            .query_opt(
                "SELECT config_json->'telegram_agent_targets'->>$2::text FROM comms_channels \
                 WHERE id = $1 AND enabled AND channel_type = 'telegram' FOR UPDATE",
                &[&channel_id, &conversation_id],
            )
            .await?
            .ok_or(StoreError::Insert)?;
        let displaced = locked
            .try_get::<_, Option<String>>(0)?
            .and_then(|stored| Uuid::parse_str(&stored).ok())
            .filter(|stored| Some(*stored) != session_id);
        let mut retire = retire_sessions.to_vec();
        if let Some(displaced) = displaced.filter(|stored| !retire.contains(stored)) {
            retire.push(displaced);
        }
        let row = tx
            .query_one(
                SET_TELEGRAM_AGENT_TARGET,
                &[&channel_id, &conversation_id, &target, &start],
            )
            .await?;
        retire_transcripts_in(tx, &retire).await?;
        Ok(row.try_get(0)?)
    })
    .await
}

/// A start as stored beside its target. The write adds `attached_at`.
fn start_entry(session: Uuid, point: TranscriptPoint) -> Value {
    let TranscriptPoint {
        device,
        inode,
        offset,
    } = point;
    json!({"session": session.to_string(), "device": device, "inode": inode, "offset": offset})
}

/// Store the start of a target that has none which fits, with the time of this write. Only an
/// enabled Telegram channel whose stored target still names the session takes it; otherwise
/// this is an error and nothing is written. The target and the queues stay as they are.
pub async fn store_telegram_agent_start(
    pool: &Pool,
    channel_id: Uuid,
    conversation_id: &str,
    session_id: Uuid,
    start: TranscriptPoint,
) -> Result<(), StoreError> {
    let start = start_entry(session_id, start);
    pool.fenced_transaction(None, async |tx| {
        let changed = tx
            .execute(
                "UPDATE comms_channels \
                 SET config_json = config_json || jsonb_build_object(\
                         'telegram_agent_target_starts', \
                         CASE jsonb_typeof(config_json->'telegram_agent_target_starts') \
                             WHEN 'object' THEN config_json->'telegram_agent_target_starts' \
                             ELSE '{}'::jsonb END \
                         || jsonb_build_object(\
                             $2::text, $4::jsonb || jsonb_build_object('attached_at', now()))), \
                     updated_at = now() \
                 WHERE id = $1 AND enabled AND channel_type = 'telegram' \
                   AND (config_json->'telegram_agent_targets'->>$2::text)::uuid = $3",
                &[&channel_id, &conversation_id, &session_id, &start],
            )
            .await?;
        if changed != 1 {
            return Err(StoreError::Insert);
        }
        Ok(())
    })
    .await
}

/// Retire the unfinished queue when an attachment has no durable target to update.
pub async fn cancel_transcript_messages(pool: &Pool, session: Uuid) -> Result<(), StoreError> {
    pool.fenced_transaction(None, async |tx| retire_transcripts_in(tx, &[session]).await)
        .await
}

async fn retire_transcripts_in(tx: &Transaction<'_>, sessions: &[Uuid]) -> Result<(), StoreError> {
    if !sessions.is_empty() {
        tx.execute(
            "UPDATE comms_messages SET status = 'cancelled', \
                 error = 'Transcript attachment changed before delivery' \
             WHERE session_id = ANY($1::uuid[]) AND direction = 'outbound' \
               AND metadata_json ? 'transcript_message_id' AND status IN ('pending', 'failed')",
            &[&sessions],
        )
        .await?;
    }
    Ok(())
}

/// Python's `list_messages` statement (`storage/communications.py:551-577`): each filter
/// applies only when given, newest first, then the page.
const LIST_MESSAGES: &str = "\
SELECT id, channel_id, identity_id, direction, content, content_type, platform_message_id, \
       platform_thread_id, session_id, status, error, metadata_json, created_at \
FROM comms_messages \
WHERE ($1::uuid IS NULL OR channel_id = $1) \
  AND ($2::uuid IS NULL OR session_id = $2) \
  AND ($3::text IS NULL OR direction = $3) \
ORDER BY created_at DESC LIMIT $4 OFFSET $5";

/// The messages `query` selects, newest first (`storage/communications.py:551`).
pub async fn list_messages(
    pool: &Pool,
    query: &MessageQuery,
) -> Result<Vec<CommsMessage>, StoreError> {
    let client = pool.get().await?;
    let direction = query.direction.map(Direction::as_str);
    let rows = client
        .query(
            LIST_MESSAGES,
            &[
                &query.channel_id,
                &query.session_id,
                &direction,
                &query.limit,
                &query.offset,
            ],
        )
        .await?;
    rows.iter().map(message).collect()
}

pub(crate) fn message(row: &tokio_postgres::Row) -> Result<CommsMessage, StoreError> {
    let direction = match row.try_get::<_, &str>("direction")? {
        "inbound" => Direction::Inbound,
        "outbound" => Direction::Outbound,
        _ => return Err(StoreError::Direction),
    };
    Ok(CommsMessage {
        id: row.try_get("id")?,
        channel_id: row.try_get("channel_id")?,
        direction,
        content: row.try_get("content")?,
        created_at: row.try_get("created_at")?,
        identity_id: row.try_get("identity_id")?,
        content_type: row.try_get("content_type")?,
        platform_message_id: row.try_get("platform_message_id")?,
        platform_thread_id: row.try_get("platform_thread_id")?,
        session_id: row.try_get("session_id")?,
        status: row.try_get("status")?,
        error: row.try_get("error")?,
        metadata_json: row.try_get("metadata_json")?,
    })
}

/// The `comms_messages` columns [`message`] reads, as Python's `SELECT *` returns them.
pub(crate) const MESSAGE_COLUMNS: &str = "id, channel_id, identity_id, direction, content, content_type, \
     platform_message_id, platform_thread_id, session_id, status, error, metadata_json, created_at";

/// The stored message with this id (Python's `get_message`,
/// `storage/communications.py:484`).
pub async fn get_message(pool: &Pool, id: Uuid) -> Result<Option<CommsMessage>, StoreError> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            &format!("SELECT {MESSAGE_COLUMNS} FROM comms_messages WHERE id = $1"),
            &[&id],
        )
        .await?;
    row.as_ref().map(message).transpose()
}

/// Settles committed mailbox deliveries and retrieves pending inbound rows in order.
pub async fn recover_operator_messages(
    pool: &Pool,
    channel_id: Uuid,
) -> Result<Vec<CommsMessage>, StoreError> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE comms_messages AS msg
             SET session_id = mailbox.to_session,
                 metadata_json = msg.metadata_json - 'operator_pending'
             FROM inter_session_messages AS mailbox
             WHERE msg.channel_id = $1 AND msg.id = mailbox.id
               AND mailbox.message_type = 'telegram_message'
               AND msg.metadata_json @> '{\"operator_pending\":true}'::jsonb",
            &[&channel_id],
        )
        .await?;
        let rows = tx
            .query(
                &format!(
                    "SELECT {MESSAGE_COLUMNS} FROM comms_messages
                     WHERE channel_id = $1 AND direction = 'inbound'
                       AND metadata_json @> '{{\"operator_pending\":true}}'::jsonb
                     ORDER BY created_at, id"
                ),
                &[&channel_id],
            )
            .await?;
        rows.iter().map(message).collect()
    })
    .await
}

/// The waiting rows of the channel whose mailbox delivery committed before they were settled.
/// Their wakes may still be owed, and [`recover_operator_messages`] settles them.
pub async fn unsettled_operator_deliveries(
    pool: &Pool,
    channel_id: Uuid,
) -> Result<Vec<Uuid>, StoreError> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT msg.id FROM comms_messages AS msg
             JOIN inter_session_messages AS mailbox ON mailbox.id = msg.id
             WHERE msg.channel_id = $1 AND mailbox.message_type = 'telegram_message'
               AND msg.metadata_json @> '{\"operator_pending\":true}'::jsonb
             ORDER BY msg.created_at, msg.id",
            &[&channel_id],
        )
        .await?;
    rows.iter().map(|row| Ok(row.try_get(0)?)).collect()
}

/// The stored files of a message on this machine, oldest first.
pub async fn message_attachments(
    pool: &Pool,
    machine_id: Uuid,
    message_id: Uuid,
) -> Result<Vec<StoredAttachment>, StoreError> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT filename, content_type, local_path FROM comms_attachments
             WHERE message_id = $1 AND machine_id = $2 ORDER BY created_at",
            &[&message_id, &machine_id],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(StoredAttachment {
                filename: row.try_get(0)?,
                content_type: row.try_get(1)?,
                local_path: row.try_get(2)?,
            })
        })
        .collect()
}

/// Completes an operator row against its effective session.
pub async fn complete_operator_message(
    pool: &Pool,
    message_id: Uuid,
    session_id: Uuid,
) -> Result<(), StoreError> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE comms_messages
             SET session_id = $2, metadata_json = metadata_json - 'operator_pending'
             WHERE id = $1",
            &[&message_id, &session_id],
        )
        .await?;
        Ok(())
    })
    .await
}

/// Records the first question disposition of a pending inbound row.
pub async fn claim_operator_question(
    pool: &Pool,
    claim: &OperatorQuestionClaim,
) -> Result<bool, StoreError> {
    let (message_id, channel_id) = claim.row_ids();
    let marker = serde_json::to_value(claim).map_err(StoreError::QuestionClaim)?;
    pool.transaction(None, async |tx| {
        let written = tx
            .execute(
                "UPDATE comms_messages
                 SET metadata_json = jsonb_set(metadata_json, '{operator_question}', $3)
                 WHERE id = $1 AND channel_id = $2 AND direction = 'inbound'
                   AND metadata_json @> '{\"operator_pending\":true}'::jsonb
                   AND NOT metadata_json ? 'operator_question'",
                &[&message_id, &channel_id, &marker],
            )
            .await?;
        Ok(written == 1)
    })
    .await
}

/// Marks the waiting row `message_id` with the offline notice of its conversation. `false`
/// when the row no longer waits, or a waiting row of the conversation already has the mark.
///
/// The channel row serializes the claims: two of them may name different rows, which the
/// update's own row locks would not order.
pub async fn claim_offline_notice(
    pool: &Pool,
    channel_id: Uuid,
    conversation_id: &str,
    message_id: Uuid,
) -> Result<bool, StoreError> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "SELECT 1 FROM comms_channels WHERE id = $1 FOR NO KEY UPDATE",
            &[&channel_id],
        )
        .await?;
        // The conversation of a row is `telegram_actions::conversation_key`.
        let marked = tx
            .execute(
                "UPDATE comms_messages AS msg
                 SET metadata_json = msg.metadata_json || '{\"offline_notice\":true}'::jsonb
                 WHERE msg.id = $1 AND msg.channel_id = $2 AND msg.direction = 'inbound'
                   AND msg.metadata_json @> '{\"operator_pending\":true}'::jsonb
                   AND NOT msg.metadata_json ? 'offline_notice'
                   AND NOT EXISTS (
                     SELECT 1 FROM comms_messages AS other
                     WHERE other.channel_id = $2 AND other.direction = 'inbound'
                       AND other.metadata_json @> '{\"operator_pending\":true}'::jsonb
                       AND other.metadata_json ? 'offline_notice'
                       AND COALESCE(
                         NULLIF(other.metadata_json->>'conversation_id', ''),
                         'dm:' || (other.metadata_json->>'chat_id')
                       ) = $3
                   )",
                &[&message_id, &channel_id, &conversation_id],
            )
            .await?;
        Ok(marked == 1)
    })
    .await
}

/// Python's `get_message_by_platform_id` statement with its optional filters written as
/// `$n IS NULL OR ...`. The channel is matched through its unique name, as Python's join
/// does; `LIMIT 1` is Python's `fetchone`.
const MESSAGE_BY_PLATFORM_ID: &str = "\
FROM comms_messages \
WHERE channel_id = (SELECT id FROM comms_channels WHERE name = $1) \
  AND (platform_message_id = $2 OR metadata_json->'platform_message_ids' ? $2) \
  AND ($3::text IS NULL OR metadata_json->>'platform_destination' = $3) \
  AND ($4::text IS NULL OR direction = $4) \
LIMIT 1";

/// The message on the channel named `channel_name` whose `platform_message_id`, or one of
/// whose recorded chunk ids (`metadata_json.platform_message_ids`), is
/// `platform_message_id`, as Python's `get_message_by_platform_id`
/// (`storage/communications.py:520`) finds it. `platform_destination` and `direction`
/// narrow the match only when given; the destination is compared with
/// `metadata_json->>'platform_destination'`. Python's statement has no `ORDER BY`, so of
/// several matches one is returned in no stated order.
pub async fn message_by_platform_id(
    pool: &Pool,
    channel_name: &str,
    platform_message_id: &str,
    platform_destination: Option<&str>,
    direction: Option<Direction>,
) -> Result<Option<CommsMessage>, StoreError> {
    let client = pool.get().await?;
    let direction = direction.map(Direction::as_str);
    let row = client
        .query_opt(
            &format!("SELECT {MESSAGE_COLUMNS} {MESSAGE_BY_PLATFORM_ID}"),
            &[
                &channel_name,
                &platform_message_id,
                &platform_destination,
                &direction,
            ],
        )
        .await?;
    row.as_ref().map(message).transpose()
}

/// Python's `_insert_message` insert (`storage/communications.py:433-439`): every column but
/// `created_at`, the platform key scoped to the destination.
const INSERT_MESSAGE: &str = "\
INSERT INTO comms_messages (\
    id, channel_id, identity_id, direction, content, content_type, \
    platform_message_id, platform_thread_id, session_id, status, error, metadata_json\
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
ON CONFLICT (channel_id, (COALESCE(metadata_json->>'platform_destination', '')), \
             platform_message_id) \
WHERE platform_message_id IS NOT NULL DO NOTHING RETURNING *";

/// Python's read of the platform duplicate a skipped insert yielded to.
const PLATFORM_DUPLICATE: &str = "\
SELECT * FROM comms_messages \
WHERE channel_id = $1 AND platform_message_id = $2 \
  AND COALESCE(metadata_json->>'platform_destination', '') = $3";

/// Find the incumbent for the unique delivery key in either direction.
pub async fn message_by_delivery_key(
    pool: &Pool,
    channel: Uuid,
    destination: &str,
    platform_message_id: &str,
) -> Result<Option<CommsMessage>, StoreError> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            PLATFORM_DUPLICATE,
            &[&channel, &platform_message_id, &destination],
        )
        .await?;
    row.as_ref().map(message).transpose()
}

/// Commit the inbound row and its attachment metadata under one hub transaction.
pub async fn persist_inbound_message(
    pool: &Pool,
    machine_id: Uuid,
    message: &CommsMessage,
    attachments: &[StoredInboundAttachment],
) -> Result<Option<CommsMessage>, StoreError> {
    pool.transaction(None, async |tx| {
        insert_with_attachments(tx, machine_id, message, attachments).await
    })
    .await
}

/// Insert `message` in the caller's transaction, or yield to the platform duplicate already
/// stored, as Python's `_insert_message` (`storage/communications.py:415`) does: the
/// platform key is scoped to the destination (`ON CONFLICT (channel_id,
/// (COALESCE(metadata_json->>'platform_destination', '')), platform_message_id) WHERE
/// platform_message_id IS NOT NULL DO NOTHING`), and a skipped insert reads the row holding
/// that key, the destination compared as Python's `str()` spells it (absent or null is
/// `''`). Returns the stored row and whether this call inserted it; `Insert` when neither
/// happened. `created_at` is the column default, as Python leaves it.
pub async fn insert_message_in(
    tx: &Transaction<'_>,
    message: &CommsMessage,
) -> Result<(CommsMessage, bool), StoreError> {
    let metadata = without_sink_metadata(&message.metadata_json);
    insert_message_with_metadata_in(tx, message, &metadata).await
}

/// The inbound attachment transaction supplies its own trusted metadata after taking custody.
pub(crate) async fn insert_message_with_metadata_in(
    tx: &Transaction<'_>,
    message: &CommsMessage,
    metadata: &Value,
) -> Result<(CommsMessage, bool), StoreError> {
    let direction = message.direction.as_str();
    let inserted = tx
        .query_opt(
            INSERT_MESSAGE,
            &[
                &message.id,
                &message.channel_id,
                &message.identity_id,
                &direction,
                &message.content,
                &message.content_type,
                &message.platform_message_id,
                &message.platform_thread_id,
                &message.session_id,
                &message.status,
                &message.error,
                metadata,
            ],
        )
        .await?;
    if let Some(row) = inserted {
        return Ok((self::message(&row)?, true));
    }
    let Some(platform_message_id) = &message.platform_message_id else {
        return Err(StoreError::Insert);
    };
    let destination_key = destination_key(metadata.get("platform_destination"));
    let duplicate = tx
        .query_opt(
            PLATFORM_DUPLICATE,
            &[&message.channel_id, platform_message_id, &destination_key],
        )
        .await?;
    match duplicate {
        Some(row) => Ok((self::message(&row)?, false)),
        None => Err(StoreError::Insert),
    }
}

/// A destination as Python's `str()` spells it for the duplicate read: a string as is,
/// absent or null as `''`, any other value as its JSON text (a boolean is `true`, where
/// Python writes `True`).
fn destination_key(destination: Option<&Value>) -> String {
    match destination {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}
