//! Hub access to the communications tables. Each native write sets the columns Python's
//! matching statement sets, so Python reads the row as its own (D19): an identity's session
//! link here, and a message insert inside a caller's transaction ([`insert_message_in`]).

use gobby_core::postgres_pool::{Pool, PoolError, Transaction, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::{ChannelConfig, CommsIdentity, CommsMessage, Direction};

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

const CHANNEL_COLUMNS: &str = "id, channel_type, name, enabled, config_json, webhook_secret";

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

fn channel(row: &tokio_postgres::Row) -> Result<ChannelConfig, StoreError> {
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

/// Link the identity `identity_id` to `session_id`, or unlink it with `None`, as Python's
/// `update_identity_session` does: the row changes only when the link does. `identity_id` is
/// the caller's text, cast by the server as Python's driver leaves it to.
pub async fn set_identity_session(
    pool: &Pool,
    identity_id: &str,
    session_id: Option<Uuid>,
) -> Result<(), StoreError> {
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE comms_identities SET session_id = $1, updated_at = now() \
             WHERE id = $2::text::uuid AND session_id IS DISTINCT FROM $1",
            &[&session_id, &identity_id],
        )
        .await?;
    Ok(())
}

/// Python's set statement (`storage/communications.py:139-151`): the server merges one
/// `{conversation_id: session_id}` pair into the targets map, creating the map when it is
/// missing. Both values are bound parameters.
const SET_TELEGRAM_AGENT_TARGET: &str = "\
UPDATE comms_channels \
SET config_json = jsonb_set(\
        config_json, '{telegram_agent_targets}', \
        COALESCE(config_json->'telegram_agent_targets', '{}'::jsonb) \
            || jsonb_build_object($2::text, $3::text), \
        true\
    ), updated_at = now() \
WHERE id = $1";

/// Python's clear statement (`storage/communications.py:125-137`): the server removes one
/// key from the targets map, leaving `{}` after the last one. The key is a bound parameter.
const CLEAR_TELEGRAM_AGENT_TARGET: &str = "\
UPDATE comms_channels \
SET config_json = jsonb_set(\
        config_json, '{telegram_agent_targets}', \
        COALESCE(config_json->'telegram_agent_targets', '{}'::jsonb) - $2::text, \
        true\
    ), updated_at = now() \
WHERE id = $1";

/// Set (`Some`) or remove (`None`) one key of the channel's
/// `config_json.telegram_agent_targets` in one statement, leaving every other configuration
/// key and target alone, as Python's `set_telegram_agent_target` does: the value is the
/// session id as text, so Python reads the map back unchanged. The server applies the change
/// to the row's current value, so the configuration is never read here, rewritten whole or
/// returned.
pub async fn set_telegram_agent_target(
    pool: &Pool,
    channel_id: Uuid,
    conversation_id: &str,
    session_id: Option<Uuid>,
) -> Result<(), StoreError> {
    let client = pool.get().await?;
    match session_id {
        Some(session_id) => {
            let session_id = session_id.to_string();
            client
                .execute(
                    SET_TELEGRAM_AGENT_TARGET,
                    &[&channel_id, &conversation_id, &session_id],
                )
                .await?;
        }
        None => {
            client
                .execute(
                    CLEAR_TELEGRAM_AGENT_TARGET,
                    &[&channel_id, &conversation_id],
                )
                .await?;
        }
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

fn message(row: &tokio_postgres::Row) -> Result<CommsMessage, StoreError> {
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
const MESSAGE_COLUMNS: &str = "id, channel_id, identity_id, direction, content, content_type, \
     platform_message_id, platform_thread_id, session_id, status, error, metadata_json, created_at";

/// The stored message with this id (Python's `get_message`,
/// `storage/communications.py:484`).
pub async fn get_message(pool: &Pool, id: Uuid) -> Result<Option<CommsMessage>, StoreError> {
    // RED stub: the read lands with GREEN.
    let _ = (pool, id, MESSAGE_COLUMNS);
    Ok(None)
}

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
    // RED stub: the read lands with GREEN.
    let _ = (
        pool,
        channel_name,
        platform_message_id,
        platform_destination,
        direction,
    );
    Ok(None)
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
    // RED stub: the insert lands with GREEN.
    let _ = (tx, message);
    Err(StoreError::Insert)
}
