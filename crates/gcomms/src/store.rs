//! Hub reads of the communications tables. Python owns every write while it exists (D19).

use gobby_core::postgres_pool::{Pool, PoolError};
use uuid::Uuid;

use crate::model::{CommsMessage, Direction};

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
    #[error("could not read communications messages")]
    Read(#[from] tokio_postgres::Error),
    /// A stored direction outside `comms_messages_direction_check`.
    #[error("a communications message has an unknown direction")]
    Direction,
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
