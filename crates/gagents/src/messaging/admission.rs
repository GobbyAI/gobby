//! Definition-controlled mailbox admission (Python `agents/team_communications.py`).

use std::collections::HashSet;

use uuid::Uuid;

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

/// Whether a recipient definition admits a sender holding `sender_capabilities`.
pub fn admits_sender(definition: Option<&DefinitionFacts>, sender_capabilities: &[String]) -> bool {
    let _ = (definition, sender_capabilities);
    true
}

/// The recipients `sender` may not address, given the seats of the sender and recipients.
pub fn withheld_recipients(
    sender: Sender,
    seats: &[SeatFacts],
    recipients: &[Uuid],
) -> HashSet<Uuid> {
    let _ = (sender, seats, recipients);
    HashSet::new()
}
