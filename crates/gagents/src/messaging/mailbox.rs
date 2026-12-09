//! Shared mailbox row model and transactional storage.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::Value;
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

/// Insert one already-resolved mailbox row in the caller's transaction.
pub async fn insert_in(_tx: &Transaction<'_>, _message: &Message) -> Result<(), TransactionError> {
    Ok(())
}

/// Read a stored row for trusted in-process callers. External admission is separate.
pub async fn get_in(_tx: &Transaction<'_>, _id: Uuid) -> Result<Option<Message>, TransactionError> {
    Ok(None)
}
