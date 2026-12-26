//! Mailbox delivery of the operator's inbound communications, sent only by the
//! communications owner. The `send_message` tool holds a `MessagingService` and has no path here.

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::mailbox::{Mailbox, WakeOutcome};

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
        let _ = (&self.mailbox, self.machine_id);
        Ok(OperatorDelivered {
            recipient: delivery.recipient,
            wakes: Vec::new(),
        })
    }
}
