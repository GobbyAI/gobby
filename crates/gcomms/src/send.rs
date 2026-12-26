//! The send seam: one adapter send carried to Python's communications manager through the
//! `communications.send` worker op (`src/gobby/worker/services.py`). Python owns every live
//! adapter connection until COMMS-2 activates (CP-WAVE5-CUT), so the native send rows reach
//! the platforms only through this seam until then. Nothing binds it yet.

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

mod http;
pub mod surfaces;

/// One send, as the op's `mode` selects it.
#[derive(Debug, Clone, PartialEq)]
pub enum SendRequest {
    /// `CommunicationsManager.send_message(channel_name, content, session_id, metadata)`.
    Message {
        channel_name: String,
        content: String,
        session_id: Option<String>,
        metadata: Option<Map<String, Value>>,
        /// Derived from the tool context when the caller supplies a keyboard.
        callback_project_id: Option<String>,
    },
    /// `CommunicationsManager.send_proactive(channel_name, conversation_id, content,
    /// content_type)`.
    Proactive {
        channel_name: String,
        conversation_id: String,
        content: String,
        content_type: String,
    },
}

/// The owner's answer to a send that ran.
#[derive(Debug, Clone, PartialEq)]
pub enum SendOutcome {
    /// The message reached the platform: the stored message, as Python's `asdict` gives it.
    Sent(Map<String, Value>),
    /// The message was stored but its status is not `sent`; `error` is the message's error.
    Failed {
        message: Map<String, Value>,
        error: Option<String>,
    },
    /// The manager raised `ChannelNotFoundError`, with its text.
    NotFound(String),
    /// The manager raised another `ValueError`: its text and its class name, which Python's
    /// `send_message` tool returns as `error_type`.
    Invalid { error: String, error_type: String },
}

/// Why a send has no outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// No owner serves the op, or the owner holds no communications manager. Nothing was sent.
    Unavailable,
    /// The owner raised another exception, with the text Python's tools return for it.
    Raised(String),
    /// The outcome is unknown: the deadline passed after the call was written, or the reply
    /// was unreadable.
    Unknown,
}

/// A send call.
pub type SendCall<'a> = BoxFut<'a, Result<SendOutcome, SendError>>;

/// The owner of adapter sends.
pub trait CommsSend: Send + Sync {
    fn send<'a>(&'a self, request: &'a SendRequest) -> SendCall<'a>;
}
