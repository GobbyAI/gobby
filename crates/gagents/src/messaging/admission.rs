//! Definition-controlled mailbox admission (Python `agents/team_communications.py`).

use std::collections::HashSet;

use gobby_core::capabilities::holds_capability;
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
