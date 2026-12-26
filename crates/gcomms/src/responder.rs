//! Chat replies to inbound messages: Python's `CommunicationsResponder`
//! (`src/gobby/communications/responder.py`). Nothing registers it yet.
//!
//! The core serves every channel type. It applies the channel's access policy, runs commands at
//! once, and queues ordinary messages as turns, one at a time per conversation.
//!
//! An answer to a decision is owed exactly one turn. The answers to run come only from the
//! ledger's own list of pending answers: a message that carries an answer starts a pass over that
//! list and is never claimed by its own id.
//!
//! Two differences from Python. The epoch that marks a claim names the lease as well as the
//! daemon, so an answer started under a lost lease becomes in doubt when the next lease starts.
//! And the access policy is read again when a queued turn starts.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::answer_ledger::AnswerTurns;
use crate::model::{ChannelConfig, CommsMessage};
use crate::store::StoreError;
use crate::telegram_decisions::{DecisionError, Responder};

/// Turns one conversation may have running and waiting together.
pub const MAX_PENDING_TURNS: usize = 8;

/// The reply to a message that finds its conversation full.
pub const BUSY_RESPONSE: &str =
    "This conversation is busy. Try again after a pending response finishes.";

/// Waits between attempts to deliver an owed answer or show its status; the last one repeats.
pub const RETRY_DELAYS: [Duration; 7] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(32),
    Duration::from_secs(60),
];

/// How long a stop waits for the statuses of the answers it interrupted.
pub const STATUS_GRACE: Duration = Duration::from_secs(5);

/// One admitted message, as a backend receives it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResponderContext {
    pub channel: ChannelConfig,
    pub message: CommsMessage,
    pub conversation_id: String,
    pub sender_id: String,
    pub is_group: bool,
    /// The channel's responder settings, overridden by those of the message's group.
    pub responder_config: Map<String, Value>,
}

/// A turn or command that failed. The cause stays with the backend, which logs it.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("the chat backend failed")]
pub struct BackendError;

/// The text to send back, if any.
pub type BackendReply<'a> = BoxFut<'a, Result<Option<String>, BackendError>>;

/// The chat behind the responder.
pub trait ResponderBackend: Send + Sync {
    /// Runs one agent turn. Dropping the future stops it.
    fn run_turn(&self, context: ResponderContext) -> BackendReply<'_>;
    fn new_session(&self, context: ResponderContext) -> BackendReply<'_>;
    fn reset_session(&self, context: ResponderContext) -> BackendReply<'_>;
    fn stop_turn(&self, context: ResponderContext) -> BackendReply<'_>;
    fn status(&self, context: ResponderContext) -> BackendReply<'_>;
    fn help(&self, context: ResponderContext) -> BackendReply<'_>;
}

/// A platform call that failed. The cause stays with the sender, which logs it.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("the platform call failed")]
pub struct PlatformError;

/// The channels a responder answers on.
pub trait ResponderComms: Send + Sync {
    /// The channel as it is configured now.
    fn channel(&self, id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>>;

    /// Sends `content` to a conversation of the named channel.
    fn send<'a>(
        &'a self,
        channel: &'a str,
        conversation_id: &'a str,
        session_id: Option<Uuid>,
        content: &'a str,
    ) -> BoxFut<'a, Result<(), PlatformError>>;

    /// Sets the bot's reaction on a message, or clears it.
    fn set_reaction<'a>(
        &'a self,
        channel: &'a str,
        conversation_id: &'a str,
        platform_message_id: &'a str,
        reaction: Option<&'a str>,
    ) -> BoxFut<'a, Result<(), PlatformError>>;

    /// Shows an answer's stored status on its decision message, and records it as shown.
    fn show_status<'a>(&'a self, answer: &'a CommsMessage)
    -> BoxFut<'a, Result<(), DecisionError>>;
}

/// Admits, routes and queues inbound messages, and delivers what their turns reply.
pub struct CommunicationsResponder;

impl CommunicationsResponder {
    /// `pool` is the pool the ledger writes through; its fence tells one lease from the next.
    pub fn new(
        _comms: Arc<dyn ResponderComms>,
        _backend: Arc<dyn ResponderBackend>,
        _answers: Arc<dyn AnswerTurns>,
        _pool: Arc<Pool>,
        _daemon_epoch: Uuid,
    ) -> Self {
        Self
    }

    /// Starts answering owed decisions under the lease `fence` names: marks the answers an
    /// earlier lease started as in doubt, shows the statuses that never reached the platform,
    /// and queues the pending answers. No answer is claimed before the marking succeeds, and a
    /// storage failure is retried with [`RETRY_DELAYS`]. Turns of an earlier lease are stopped
    /// first, as [`Self::lose_lease`] stops them.
    pub async fn bind_lease(&self, _fence: &WriteFence) {}

    /// Stops every turn, running or queued, and every retry. Owed answers wait for the next
    /// [`Self::bind_lease`]. The daemon calls this when it loses its lease, so that no turn goes
    /// on acting beside the daemon that holds the next one.
    pub async fn lose_lease(&self) {}

    /// Whether `handle_message` would answer this ordinary message with a turn or a command.
    pub async fn will_respond(&self, _message: &CommsMessage) -> bool {
        false
    }

    /// Waits for the queued turns.
    pub async fn drain(&self) {}

    /// Stops the retries and every queued turn. Answers whose turns this interrupts become in
    /// doubt, and their statuses get [`STATUS_GRACE`] to reach the platform.
    pub async fn stop(&self) {}
}

impl Responder for CommunicationsResponder {
    fn handle_message(&self, _message: CommsMessage) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}
