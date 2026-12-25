//! Shared PostgreSQL conversation history and append operations.

use gobby_core::postgres_pool::{Pool, PoolError, Transaction, TransactionError};
use serde_json::Value;
use tokio_postgres::{Row, error::SqlState};
use uuid::Uuid;

use crate::wire::{HistoryMessage, HistoryPage, decode_optional_fields};

/// Borrowed fields for a message append. An absent sequence allocates the next one.
pub struct NewMessage<'a> {
    pub conversation_id: &'a str,
    pub role: &'a str,
    pub content: &'a str,
    pub seq: Option<i32>,
    pub tool_calls: Option<&'a Value>,
    pub content_blocks: Option<&'a Value>,
    pub metadata: Option<&'a Value>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("chat attachment cleanup fence for conversation {conversation} is {state}")]
    CleanupFenceConflict { conversation: String, state: String },
    #[error("chat sequence {seq} already exists in conversation {conversation}")]
    DuplicateSequence {
        conversation: String,
        seq: i32,
        #[source]
        source: tokio_postgres::Error,
    },
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Transaction(#[from] TransactionError),
    #[error("could not read chat history")]
    Read(#[from] tokio_postgres::Error),
    #[error("could not delete chat history")]
    Delete(#[source] tokio_postgres::Error),
}

/// Delete every stored message of one conversation and return how many went, as
/// Python's `delete_messages` does with one statement.
pub async fn delete(pool: &Pool, conversation_id: &str) -> Result<u64, StoreError> {
    pool.transaction(None, async |txn| {
        txn.execute(
            "DELETE FROM chat_messages WHERE conversation_id = $1",
            &[&conversation_id],
        )
        .await
        .map_err(|error| match error {
            TransactionError::Server(source) => StoreError::Delete(source),
            error => error.into(),
        })
    })
    .await
}

/// Append under the conversation's cleanup fence and return the stored message ID.
pub async fn save(pool: &Pool, message: &NewMessage<'_>) -> Result<Uuid, StoreError> {
    let id = Uuid::new_v4();
    pool.transaction(None, async |txn| {
        if !message.conversation_id.is_empty() {
            lock_producer_fence(txn, message.conversation_id).await?;
        }

        if let Some(seq) = message.seq {
            let inserted = txn
                .execute(
                    "INSERT INTO chat_messages (
                        id, conversation_id, role, content, tool_calls_json,
                        content_blocks_json, metadata_json, seq
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                    &[
                        &id,
                        &message.conversation_id,
                        &message.role,
                        &message.content,
                        &message.tool_calls,
                        &message.content_blocks,
                        &message.metadata,
                        &seq,
                    ],
                )
                .await;
            match inserted {
                Err(TransactionError::Server(source))
                    if source.as_db_error().is_some_and(|error| {
                        error.code() == &SqlState::UNIQUE_VIOLATION
                            && error.constraint() == Some("chat_messages_conversation_seq_unique")
                    }) =>
                {
                    return Err(StoreError::DuplicateSequence {
                        conversation: message.conversation_id.to_owned(),
                        seq,
                        source,
                    });
                }
                result => result?,
            };
        } else {
            loop {
                let inserted = txn
                    .query_opt(
                        "INSERT INTO chat_messages (
                            id, conversation_id, role, content, tool_calls_json,
                            content_blocks_json, metadata_json, seq
                        )
                        SELECT $1, $2, $3, $4, $5, $6, $7, COALESCE(MAX(seq), 0) + 1
                        FROM chat_messages WHERE conversation_id = $2
                        ON CONFLICT (conversation_id, seq) DO NOTHING RETURNING id",
                        &[
                            &id,
                            &message.conversation_id,
                            &message.role,
                            &message.content,
                            &message.tool_calls,
                            &message.content_blocks,
                            &message.metadata,
                        ],
                    )
                    .await?;
                if inserted.is_some() {
                    break;
                }
            }
        }
        Ok(id)
    })
    .await
}

async fn lock_producer_fence(txn: &Transaction<'_>, conversation: &str) -> Result<(), StoreError> {
    txn.execute(
        "INSERT INTO chat_attachment_cleanup_fences (scope_kind, scope_id, state)
         VALUES ('conversation', $1, 'idle') ON CONFLICT (scope_kind, scope_id) DO NOTHING",
        &[&conversation],
    )
    .await?;
    let row = txn
        .query_one(
            "SELECT state FROM chat_attachment_cleanup_fences
             WHERE scope_kind = 'conversation' AND scope_id = $1 FOR UPDATE",
            &[&conversation],
        )
        .await?;
    let state: String = row.try_get("state").map_err(TransactionError::from)?;
    if state != "idle" {
        return Err(StoreError::CleanupFenceConflict {
            conversation: conversation.to_owned(),
            state,
        });
    }
    Ok(())
}

/// Read an ordered page, then read the conversation-wide maximum in a separate statement.
pub async fn history(
    pool: &Pool,
    conversation: &str,
    after_seq: i32,
    limit: i64,
) -> Result<HistoryPage, StoreError> {
    let client = pool.get().await?;
    // Only scalar number truthiness reaches the wire. Compare it as JSONB so
    // PostgreSQL numerics outside Rust's JSON number range still decode correctly.
    let rows = client
        .query(
            "SELECT id, conversation_id, role, content, seq, created_at,
                    CASE WHEN jsonb_typeof(tool_calls_json) = 'number'
                         THEN to_jsonb(tool_calls_json <> '0'::jsonb)
                         ELSE tool_calls_json END AS tool_calls_json,
                    CASE WHEN jsonb_typeof(content_blocks_json) = 'number'
                         THEN to_jsonb(content_blocks_json <> '0'::jsonb)
                         ELSE content_blocks_json END AS content_blocks_json,
                    CASE WHEN jsonb_typeof(metadata_json) = 'number'
                         THEN to_jsonb(metadata_json <> '0'::jsonb)
                         ELSE metadata_json END AS metadata_json
             FROM chat_messages WHERE conversation_id = $1 AND seq > $2
             ORDER BY seq ASC, id ASC LIMIT $3",
            &[&conversation, &after_seq, &limit],
        )
        .await?;
    let messages = rows.iter().map(history_message).collect::<Result<_, _>>()?;
    let max_seq = client
        .query_one(
            "SELECT COALESCE(MAX(seq), 0) FROM chat_messages WHERE conversation_id = $1",
            &[&conversation],
        )
        .await?
        .try_get(0)?;
    Ok(HistoryPage { messages, max_seq })
}

fn history_message(row: &Row) -> Result<HistoryMessage, tokio_postgres::Error> {
    Ok(HistoryMessage {
        id: row.try_get("id")?,
        conversation_id: row.try_get("conversation_id")?,
        role: row.try_get("role")?,
        content: row.try_get("content")?,
        seq: row.try_get("seq")?,
        created_at: row.try_get("created_at")?,
        optional: decode_optional_fields(
            row.try_get("tool_calls_json")?,
            row.try_get("content_blocks_json")?,
            row.try_get("metadata_json")?,
        ),
    })
}
