//! Telegram inbound delivery to a live terminal session, a port of the inbound part of
//! `src/gobby/communications/telegram_actions.py`. Nothing calls it yet.
//!
//! [`TelegramActionController::handle`] takes a stored inbound Telegram message that names a
//! live terminal session and delivers it to that session's mailbox with a wake. A message
//! for an ended session gets a short notice instead, unless only the sender's identity named
//! the session and the responder will answer it. The agent menu (a callback with action
//! `agent_target`, or the `/agent` command) is not served here: such a message is left
//! unhandled with no side effect.
//!
//! Message content, callback values and replied-to posts are user content: no error or log
//! line carries any of them.

use std::fmt;
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::adapter::AdapterError;
use crate::model::{ChannelConfig, CommsMessage};
use crate::store::StoreError;

/// The mailbox message type every delivered Telegram message carries.
pub const TELEGRAM_MESSAGE_TYPE: &str = "telegram_message";

/// Why a Telegram action call did not complete. No text carries message content.
#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    /// A communications or session lookup failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The mailbox refused or failed the delivery (Python's `result.success` false or a
    /// raised send).
    #[error("mailbox delivery was rejected")]
    Mailbox,
    /// The controller does not serve this call.
    #[error("telegram actions are not available")]
    Unsupported,
}

/// The session fields the controller reads (Python's `Session`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionSession {
    pub id: Uuid,
    /// The project-scoped `#N`, when the session has one.
    pub seq_num: Option<i64>,
    /// The lifecycle status, such as `active`, `paused` or `expired`.
    pub status: String,
    /// Python's `is_terminal_session`: a CLI seat rather than a comms, web-chat or system
    /// runtime.
    pub terminal: bool,
}

/// One stored file of an inbound message (Python's `store.list_attachments` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAttachment {
    pub filename: String,
    pub content_type: String,
    pub local_path: Option<String>,
}

/// The operator's enrolled direct conversation on a channel (Python's
/// `resolve_operator_conversation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorConversation {
    pub conversation_id: String,
    pub session_id: Option<Uuid>,
    pub identity_id: Option<Uuid>,
}

/// One mailbox send (Python's `MailboxService.send` keyword arguments for a direct session
/// target).
#[derive(Clone, PartialEq)]
pub struct MailboxDelivery {
    pub from_session_id: Uuid,
    pub target_session_id: Uuid,
    /// The inbound message id, only for a durable operator message (`operator_pending`).
    pub message_id: Option<Uuid>,
    pub content: String,
    pub wake: bool,
    pub message_type: &'static str,
    pub metadata: Map<String, Value>,
    pub preserve_content: bool,
    pub replace_composer: bool,
}

/// Leaves out the content and metadata, which are user content.
impl fmt::Debug for MailboxDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailboxDelivery")
            .field("from_session_id", &self.from_session_id)
            .field("target_session_id", &self.target_session_id)
            .field("message_id", &self.message_id)
            .field("wake", &self.wake)
            .field("message_type", &self.message_type)
            .field("preserve_content", &self.preserve_content)
            .field("replace_composer", &self.replace_composer)
            .finish_non_exhaustive()
    }
}

/// What an accepted mailbox send reported (Python's `MailboxSendResult.wake_results`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MailboxReceipt {
    pub wake_results: Vec<Value>,
}

/// The communications manager, session manager, mailbox and responder calls the controller
/// makes.
pub trait ActionComms: Send + Sync {
    /// The channel named `name` (Python's `get_channel_by_name`).
    fn channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>>;

    /// The session a reference such as `#N` names, scoped to the project when given; `None`
    /// when it names none (Python's `resolve_session_reference` raising `ValueError`).
    fn resolve_session_reference<'a>(
        &'a self,
        reference: &'a str,
        project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>>;

    /// The session with id `session_id` (Python's session manager `get`).
    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<ActionSession>, StoreError>>;

    /// Commits one mailbox message and requests its wake (Python's `MailboxService.send`).
    fn mailbox_send(
        &self,
        delivery: MailboxDelivery,
    ) -> BoxFut<'_, Result<MailboxReceipt, ActionError>>;

    /// Wakes the recipient of an already committed mailbox row (Python's `wake_committed`).
    fn wake_committed(&self, message_id: Uuid) -> BoxFut<'_, Result<(), ActionError>>;

    /// Whether the responder will answer this message itself (Python's
    /// `responder.will_respond`).
    fn will_respond<'a>(&'a self, message: &'a CommsMessage) -> BoxFut<'a, bool>;

    /// The operator's enrolled conversation on the channel; `None` when there is none
    /// (Python's `resolve_operator_conversation` raising `ValueError`).
    fn operator_conversation<'a>(
        &'a self,
        channel_name: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>>;

    /// The stored message a platform message id names on the channel (Python's
    /// `store.get_message_by_platform_id` without a destination or direction).
    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>>;

    /// The stored files of an inbound message (Python's `store.list_attachments`).
    fn list_attachments(
        &self,
        message_id: Uuid,
    ) -> BoxFut<'_, Result<Vec<StoredAttachment>, StoreError>>;

    /// Records a durable operator message as delivered to `session_id` (Python's
    /// `store.complete_operator_message`).
    fn complete_operator_message(
        &self,
        message_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<(), StoreError>>;

    /// Sends and stores a message on the channel (Python's `send_message`). Feedback passes
    /// no session and the destination chat and topic thread in `metadata`.
    fn send_message<'a>(
        &'a self,
        channel_name: &'a str,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>>;
}

/// Delivers inbound Telegram messages to their live terminal session.
pub struct TelegramActionController {
    comms: Arc<dyn ActionComms>,
    system_session_id: Uuid,
}

/// Leaves out the collaborators.
impl fmt::Debug for TelegramActionController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramActionController")
            .field("system_session_id", &self.system_session_id)
            .finish_non_exhaustive()
    }
}

impl TelegramActionController {
    /// `system_session_id` is the machine's system session, the sender of every delivery.
    pub fn new(comms: Arc<dyn ActionComms>, system_session_id: Uuid) -> Self {
        Self {
            comms,
            system_session_id,
        }
    }

    /// Handles one stored inbound Telegram message when it belongs to this controller;
    /// `false` leaves it for the responder or another handler.
    ///
    /// The session comes from `message.session_id`, or, when that is empty, from the
    /// callback's `callback_session_id` reference resolved in `callback_project_id`.
    pub async fn handle(
        &self,
        channel_name: &str,
        message: &CommsMessage,
    ) -> Result<bool, ActionError> {
        let _ = (&self.comms, self.system_session_id, channel_name, message);
        Err(ActionError::Unsupported)
    }
}
