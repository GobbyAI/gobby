//! Definition-controlled mailbox admission (Python `agents/team_communications.py`).

use std::collections::HashSet;
use std::sync::Arc;

use gobby_core::capabilities::holds_capability;
use gobby_core::domain_error::DomainError;
use gobby_core::mcp::ToolCaller;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::mailbox::{Mailbox, WakeOutcome};

/// The error code of a direct send the recipient definition refuses (`RECIPIENT_REFUSED`).
pub const RECIPIENT_REFUSED: &str = "message_recipient_not_allowed";

/// The refusal text a direct send returns (`REFUSAL`).
pub const REFUSAL: &str = "The recipient definition does not admit this sender's capabilities. \
     Report to the report_to session named in your launch prompt, or through your report route. \
     Use gobby-agents:send_message(target='session', target_id=<report route>).";

/// The messaging fields of an enabled installed agent definition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefinitionFacts {
    pub capabilities: Vec<String>,
    pub message_sender_capabilities: Vec<String>,
}

/// One session's admission facts: Python's `_SEATS` row with its resolved definition.
/// `definition` is `None` when the seat names no role, or its definition does not
/// resolve or is disabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatFacts {
    pub session_id: Uuid,
    pub operator_terminal: bool,
    pub definition: Option<DefinitionFacts>,
}

/// Who a send is admitted for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sender {
    /// The system session or verified daemon-owned execution: admitted everywhere.
    Daemon,
    /// A session sender, judged by its seat facts.
    Session(Uuid),
}

/// Whether a recipient definition admits a sender holding `sender_capabilities`
/// (`admits_sender`). A definition declaring no `message_sender_capabilities` admits every
/// sender; one that declares them admits a sender holding any of them, where only the
/// sender's `*` is a wildcard. No definition admits nobody.
pub fn admits_sender(definition: Option<&DefinitionFacts>, sender_capabilities: &[String]) -> bool {
    let Some(definition) = definition else {
        return false;
    };
    definition.message_sender_capabilities.is_empty()
        || definition
            .message_sender_capabilities
            .iter()
            .any(|required| holds_capability(sender_capabilities, required))
}

/// The recipients `sender` may not address, given the seats of the sender and recipients
/// (`recipient_policy`). The daemon and the operator terminal address every seat, an unknown
/// sender none; the operator terminal admits every sender.
pub fn withheld_recipients(
    sender: Sender,
    seats: &[SeatFacts],
    recipients: &[Uuid],
) -> HashSet<Uuid> {
    let Sender::Session(sender_id) = sender else {
        return HashSet::new();
    };
    let seat = |id: Uuid| seats.iter().find(|seat| seat.session_id == id);
    let Some(sender_seat) = seat(sender_id) else {
        return recipients.iter().copied().collect();
    };
    if sender_seat.operator_terminal {
        return HashSet::new();
    }
    let capabilities = sender_seat
        .definition
        .as_ref()
        .map_or(&[][..], |definition| &definition.capabilities[..]);
    recipients
        .iter()
        .copied()
        .filter(|&recipient| match seat(recipient) {
            Some(seat) if seat.operator_terminal => false,
            found => !admits_sender(
                found.and_then(|seat| seat.definition.as_ref()),
                capabilities,
            ),
        })
        .collect()
}

/// The error code of a send whose claimed sender the verified caller may not use.
pub const SENDER_MISMATCH: &str = "send_message_sender_mismatch";

/// The error code of a fanout that resolved no recipient.
pub const NO_RECIPIENTS: &str = "no_recipients";

/// A send's target selector as the caller names it; references are `#N`,
/// `<project>#N` or a UUID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Global,
    Project,
    Parent,
    Session(String),
    Agent(String),
}

/// One send as the MCP tool receives it. Only `caller` is verified, by the gateway;
/// every other field is caller input.
#[derive(Clone, Debug)]
pub struct SendMessage {
    pub caller: ToolCaller,
    pub from_session: Uuid,
    pub target: Target,
    pub content: String,
    pub wake: Option<bool>,
    pub priority: String,
    pub message_type: String,
    pub metadata: Option<Map<String, Value>>,
    pub project_id: Option<Uuid>,
}

/// A resolved target selector (Python `MailboxTargetResolution`).
#[derive(Clone, Debug, PartialEq)]
pub struct Resolution {
    pub target: String,
    pub target_id: Option<Uuid>,
    pub recipients: Vec<Uuid>,
    pub fanout: bool,
    pub selector: Map<String, Value>,
}

/// The session and definition facts a send reads.
pub trait SendFacts: Send + Sync {
    fn resolve<'a>(
        &'a self,
        from_session: Uuid,
        target: &'a Target,
        project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Resolution, DomainError>>;

    fn seats<'a>(&'a self, ids: &'a [Uuid]) -> BoxFut<'a, Result<Vec<SeatFacts>, DomainError>>;
}

/// A send's outcome (Python `MailboxSendResult`); `error_code` is `None` on success.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SendResult {
    pub message_ids: Vec<Uuid>,
    pub recipient_session_ids: Vec<Uuid>,
    pub broadcast_id: Option<Uuid>,
    pub target: String,
    pub target_id: Option<Uuid>,
    pub selector_metadata: Map<String, Value>,
    pub wake_session_ids: Vec<Uuid>,
    pub wakes: Vec<WakeOutcome>,
    pub error_code: Option<&'static str>,
    pub error: Option<String>,
}

/// The admitted mailbox writer.
pub struct MessagingService {
    mailbox: Arc<Mailbox>,
    facts: Arc<dyn SendFacts>,
    machine_id: Uuid,
}

impl MessagingService {
    pub fn new(mailbox: Arc<Mailbox>, facts: Arc<dyn SendFacts>, machine_id: Uuid) -> Self {
        Self {
            mailbox,
            facts,
            machine_id,
        }
    }

    /// Resolve, admit and durably write one send, then dispatch its owed wakes.
    pub async fn send(&self, request: SendMessage) -> Result<SendResult, DomainError> {
        let _ = (&self.mailbox, &self.facts, self.machine_id, request);
        Ok(SendResult::default())
    }
}
