//! Session-end lifecycle planning, after ingress admission.

use crate::adapters::hook_types::SessionEndReason;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEndStatus {
    AwaitingHandoff,
    Idle,
    Paused,
    Interrupted,
    Expired,
}

impl SessionEndStatus {
    pub fn is_terminal_outcome(self) -> bool {
        self == Self::Expired
    }
}

/// Classify the requested lifecycle outcome. The caller owns admission,
/// live-session checks and the actual conditional status transition.
pub fn classify_end_status(
    reason: SessionEndReason,
    session_type: Option<&str>,
    previous_status: Option<&str>,
) -> SessionEndStatus {
    match reason {
        SessionEndReason::Compact => SessionEndStatus::AwaitingHandoff,
        SessionEndReason::Idle if session_type == Some("web_chat") => match previous_status {
            Some("paused") => SessionEndStatus::Paused,
            Some("interrupted") => SessionEndStatus::Interrupted,
            _ => SessionEndStatus::Idle,
        },
        _ => SessionEndStatus::Expired,
    }
}
