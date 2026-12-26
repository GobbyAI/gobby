//! Mailbox delivery of the operator's inbound communications, sent only by the
//! communications owner. The `send_message` tool holds a `MessagingService` and has no path here.

use std::sync::Arc;

use chrono::Utc;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::admission::{BootstrapError, SystemSessionBootstrap, ensure_system_session_in};
use super::mailbox::{Mailbox, Message, WakeOutcome, deliveries_in, get_in};

/// The stored type of an operator message.
const MESSAGE_TYPE: &str = "telegram_message";

/// Metadata only the owner assigns; a delivery's own metadata never claims it.
const OWNED_KEYS: [&str; 4] = [
    "broadcast_id",
    "broadcast",
    "operator_comms",
    "wake_requested",
];

/// One accepted inbound message for one session.
pub struct OperatorDelivery {
    /// The communications message id, which becomes the mailbox row id.
    pub message_id: Uuid,
    pub recipient: Uuid,
    /// Stored exactly as given.
    pub content: String,
    pub metadata: Map<String, Value>,
    /// Whether the enrolled operator sent it from the conversation attached to `recipient`.
    pub operator_comms: bool,
}

/// Where a message is stored, and the wakes its delivery sent.
#[derive(Debug)]
pub struct OperatorDelivered {
    /// The stored row's session. A repeated delivery keeps the first one.
    pub recipient: Uuid,
    pub wakes: Vec<WakeOutcome>,
}

/// The system session's writer of operator messages.
pub struct OperatorMailbox {
    mailbox: Arc<Mailbox>,
    machine_id: Uuid,
}

impl OperatorMailbox {
    pub fn new(mailbox: Arc<Mailbox>, machine_id: Uuid) -> Self {
        Self {
            mailbox,
            machine_id,
        }
    }

    /// Commits the message once, then sends the wake its row still owes.
    ///
    /// The attachment may change between a commit and its retry, so a stored row with the same
    /// sender, type and content is the earlier delivery, whatever recipient or metadata the
    /// retry names. Any other row under the id is refused.
    pub async fn deliver(
        &self,
        delivery: OperatorDelivery,
    ) -> Result<OperatorDelivered, DomainError> {
        if delivery.content.trim().is_empty() {
            return Err(DomainError::new(
                DomainErrorClass::Validation,
                "content is required",
            ));
        }
        let mut metadata = delivery.metadata;
        for key in OWNED_KEYS {
            metadata.remove(key);
        }
        metadata.insert("wake_requested".into(), json!(true));
        if delivery.operator_comms {
            metadata.insert("operator_comms".into(), json!(true));
        }
        let message = Message {
            id: delivery.message_id,
            from_session: system_session_id(self.machine_id),
            to_session: delivery.recipient,
            content: delivery.content,
            priority: "normal".to_owned(),
            sent_at: Utc::now(),
            message_type: MESSAGE_TYPE.to_owned(),
            metadata: Some(Value::Object(metadata)),
            delivered_at: None,
        };
        let stored = self
            .mailbox
            .pool()
            .transaction(Some(&SystemSessionBootstrap), async |tx| {
                ensure_system_session_in(tx, self.machine_id).await?;
                Ok::<_, BootstrapError>(store_once(tx, &message).await?)
            })
            .await
            .map_err(BootstrapError::into_domain)?
            .ok_or_else(|| {
                DomainError::new(
                    DomainErrorClass::Conflict,
                    format!("mailbox row {} holds another message", message.id),
                )
            })?;
        let recipient = stored.to_session;
        let wakes = self.mailbox.dispatch_mailbox_wakes(&[stored]).await?;
        Ok(OperatorDelivered { recipient, wakes })
    }

    /// Sends the wakes these committed messages still owe. A consumed or missing row owes none.
    pub async fn wake(&self, message_ids: &[Uuid]) -> Result<Vec<WakeOutcome>, DomainError> {
        let rows = self
            .mailbox
            .pool()
            .transaction(None, async |tx| deliveries_in(tx, message_ids).await)
            .await
            .map_err(DomainError::internal)?;
        self.mailbox.dispatch_mailbox_wakes(&rows).await
    }
}

/// Insert `message`, or return the earlier delivery stored under its id. `None` when the id
/// holds another message. A concurrent delivery waits here for the first one's commit.
async fn store_once(
    tx: &Transaction<'_>,
    message: &Message,
) -> Result<Option<Message>, TransactionError> {
    tx.execute(
        "INSERT INTO inter_session_messages
            (id, from_session, to_session, content, priority, sent_at,
             message_type, metadata_json, delivered_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (id) DO NOTHING",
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
    Ok(get_in(tx, message.id).await?.filter(|stored| {
        stored.from_session == message.from_session
            && stored.message_type == message.message_type
            && stored.content == message.content
    }))
}
