//! Shared mailbox row model and transactional storage.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{FromRow, RowError, Transaction, TransactionError};
use serde_json::Value;
use tokio_postgres::Row;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub id: Uuid,
    pub from_session: Uuid,
    pub to_session: Uuid,
    pub content: String,
    pub priority: String,
    pub sent_at: DateTime<Utc>,
    pub message_type: String,
    pub metadata: Option<Value>,
    pub delivered_at: Option<DateTime<Utc>>,
}

impl FromRow for Message {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        Ok(Self {
            id: row.try_get("id")?,
            from_session: row.try_get("from_session")?,
            to_session: row.try_get("to_session")?,
            content: row.try_get("content")?,
            priority: row.try_get("priority")?,
            sent_at: row.try_get("sent_at")?,
            message_type: row.try_get("message_type")?,
            metadata: row.try_get("metadata_json")?,
            delivered_at: row.try_get("delivered_at")?,
        })
    }
}

/// Insert one already-resolved mailbox row in the caller's transaction.
pub async fn insert_in(tx: &Transaction<'_>, message: &Message) -> Result<(), TransactionError> {
    tx.execute(
        "INSERT INTO inter_session_messages
            (id, from_session, to_session, content, priority, sent_at,
             message_type, metadata_json, delivered_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        &[
            &message.id,
            &message.from_session,
            &message.to_session,
            &message.content,
            &message.priority,
            &message.sent_at,
            &message.message_type,
            &message.metadata,
            &message.delivered_at,
        ],
    )
    .await?;
    Ok(())
}

/// Read a stored row for trusted in-process callers. External admission is separate.
pub async fn get_in(tx: &Transaction<'_>, id: Uuid) -> Result<Option<Message>, TransactionError> {
    tx.query_opt_as::<Message>(
        "SELECT id, from_session, to_session, content, priority, sent_at,
                message_type, metadata_json, delivered_at
         FROM inter_session_messages WHERE id = $1",
        &[&id],
    )
    .await
}
