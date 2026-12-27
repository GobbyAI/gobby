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
//! The caller runs `handle` only on a message that inbound admission already accepted:
//! nothing here checks the sender against the channel's access policy.
//!
//! Message content, callback values and replied-to posts are user content: no error or log
//! line carries any of them.

use std::fmt;
use std::sync::Arc;

use gobby_core::casefold::casefold;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::adapter::AdapterError;
use crate::model::{ChannelConfig, CommsMessage};
use crate::store::StoreError;
use crate::telegram_formatting::{py_isspace, py_strip};

/// The mailbox message type every delivered Telegram message carries.
pub const TELEGRAM_MESSAGE_TYPE: &str = "telegram_message";

const TELEGRAM: &str = "telegram";
const AGENT_TARGET_ACTION: &str = "agent_target";
const AGENT_COMMAND: &str = "agent";
/// Routes that name one session explicitly: the responder must not answer in its place.
const EXPLICIT_SESSION_ROUTES: [&str; 3] = ["reply", "attached", "callback"];
/// Python's `LIVE_SESSION_STATUSES` (`src/gobby/storage/sessions/_constants.py`).
pub(crate) const LIVE_SESSION_STATUSES: [&str; 8] = [
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];
const ATTACHMENT_PLACEHOLDER: &str = "[Telegram attachment]";
const DELIVERY_FAILED: &str = "Delivery failed. Please send your message again.";
const ACTION_FAILED: &str = "The action could not be delivered.";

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
#[derive(Debug, Clone, PartialEq)]
pub struct MailboxReceipt {
    /// The session whose mailbox holds the message. A repeated send keeps the first one.
    pub recipient: Uuid,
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

/// Who delivers an accepted decision answer (Python's `CommsMessage.answer_delivery`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnswerDelivery {
    Mailbox,
    Responder,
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
        let Some(channel) = self.comms.channel_by_name(channel_name).await? else {
            return Ok(false);
        };
        if channel.channel_type != TELEGRAM {
            return Ok(false);
        }
        let meta = &message.metadata_json;
        match answer_delivery(meta) {
            // The responder turn is this answer's delivery.
            Some(AnswerDelivery::Responder) => return Ok(false),
            // Accepting the answer already committed its mailbox row; only the wake is left,
            // and it is best effort because wake recovery retries the row.
            Some(AnswerDelivery::Mailbox) => {
                if self.comms.wake_committed(message.id).await.is_err() {
                    tracing::warn!(
                        message_id = %message.id,
                        "could not wake the session for a decision answer"
                    );
                }
                return Ok(false);
            }
            None => {}
        }
        if is_agent_menu(message) {
            return Ok(false);
        }

        let source = match meta.get("reply_to_message_id").and_then(string_value) {
            Some(reply_id) => {
                self.comms
                    .message_by_platform_id(&channel.name, &reply_id)
                    .await?
            }
            None => None,
        };
        let Some(session_id) = self.session_target(message).await? else {
            return Ok(false);
        };
        let Some(session) = self.comms.session(session_id).await? else {
            return Ok(false);
        };
        if !session.terminal || message.content_type == "reaction" {
            return Ok(false);
        }
        if !LIVE_SESSION_STATUSES.contains(&session.status.as_str()) {
            // A reply, attached chat or button names this session, so the responder must not
            // answer in its place; an identity-only DM still falls through to it (#23292).
            let explicit = meta
                .get("session_route")
                .and_then(Value::as_str)
                .is_some_and(|route| EXPLICIT_SESSION_ROUTES.contains(&route));
            if !explicit && self.comms.will_respond(message).await {
                return Ok(false);
            }
            let notice = format!(
                "Session {} is no longer active; this message was not delivered to it.",
                session_label(&session)
            );
            self.consume_feedback(&channel, message, &notice).await;
            return Ok(true);
        }

        let source = source.filter(|source| same_telegram_chat(source, message));
        let operator_pending = truthy(meta.get("operator_pending"));
        let delivered = self
            .deliver_inbound(
                &channel,
                message,
                session.id,
                source.as_ref(),
                operator_pending,
            )
            .await;
        if delivered.is_err() {
            tracing::warn!(
                message_id = %message.id,
                session_id = %session.id,
                "could not deliver a Telegram message to its session"
            );
            if operator_pending {
                // Durable input will retry; do not ask the operator to resend it.
                return Ok(true);
            }
            if self
                .feedback(&channel, message, DELIVERY_FAILED)
                .await
                .is_err()
            {
                tracing::warn!(
                    message_id = %message.id,
                    "could not report a Telegram delivery failure"
                );
            }
        }
        Ok(true)
    }

    /// The session the message names: `message.session_id`, else a callback's server-built
    /// `callback_session_id` (a UUID directly, any other reference resolved in the callback's
    /// project). Free text never names a session here.
    async fn session_target(&self, message: &CommsMessage) -> Result<Option<Uuid>, ActionError> {
        if let Some(session_id) = message.session_id {
            return Ok(Some(session_id));
        }
        if message.content_type != "callback" {
            return Ok(None);
        }
        let meta = &message.metadata_json;
        let Some(reference) = meta.get("callback_session_id").and_then(string_value) else {
            return Ok(None);
        };
        if let Ok(session_id) = Uuid::parse_str(&reference) {
            return Ok(Some(session_id));
        }
        let project_id = meta
            .get("callback_project_id")
            .and_then(string_value)
            .and_then(|project| Uuid::parse_str(&project).ok());
        let resolved = self
            .comms
            .resolve_session_reference(&reference, project_id)
            .await?;
        if resolved.is_none() {
            tracing::info!(
                message_id = %message.id,
                "Telegram callback did not resolve its session reference"
            );
        }
        Ok(resolved)
    }

    /// Commits the message to the session's mailbox with a wake (Python's `_deliver_inbound`).
    /// Every failure, a lookup's included, is a delivery failure for the caller.
    async fn deliver_inbound(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
        session_id: Uuid,
        source: Option<&CommsMessage>,
        operator_pending: bool,
    ) -> Result<(), ActionError> {
        let meta = &message.metadata_json;
        let raw = |key: &str| meta.get(key).cloned().unwrap_or(Value::Null);
        let mut metadata = Map::new();
        metadata.insert("channel".to_owned(), Value::String(channel.name.clone()));
        metadata.insert("sender".to_owned(), raw("external_user_id"));
        metadata.insert("sender_username".to_owned(), raw("external_username"));
        metadata.insert(
            "communications_message_id".to_owned(),
            Value::String(message.id.to_string()),
        );
        metadata.insert("telegram_chat_id".to_owned(), raw("chat_id"));
        metadata.insert(
            "telegram_platform_message_id".to_owned(),
            message
                .platform_message_id
                .clone()
                .map_or(Value::Null, Value::String),
        );
        metadata.insert("reply_to_message_id".to_owned(), raw("reply_to_message_id"));
        metadata.insert(
            "replied_to_post".to_owned(),
            source.map_or(Value::Null, |source| Value::String(source.content.clone())),
        );
        metadata.insert("callback_data".to_owned(), raw("callback_value"));
        if message.content_type == "attachment" {
            let references: Vec<Value> = self
                .comms
                .list_attachments(message.id)
                .await?
                .into_iter()
                .filter_map(|attachment| {
                    let local_path = attachment.local_path.filter(|path| !path.is_empty())?;
                    let mut reference = Map::new();
                    reference.insert("filename".to_owned(), Value::String(attachment.filename));
                    reference.insert(
                        "content_type".to_owned(),
                        Value::String(attachment.content_type),
                    );
                    reference.insert("local_path".to_owned(), Value::String(local_path));
                    Some(Value::Object(reference))
                })
                .collect();
            if !references.is_empty() {
                metadata.insert("attachments".to_owned(), Value::Array(references));
            }
        }
        let content = if message.content.is_empty() {
            ATTACHMENT_PLACEHOLDER.to_owned()
        } else {
            message.content.clone()
        };
        let replace_composer = self
            .attached_operator_message(channel, message, session_id)
            .await?;
        let receipt = self
            .comms
            .mailbox_send(MailboxDelivery {
                from_session_id: self.system_session_id,
                target_session_id: session_id,
                message_id: operator_pending.then_some(message.id),
                content,
                wake: true,
                message_type: TELEGRAM_MESSAGE_TYPE,
                metadata,
                preserve_content: true,
                replace_composer,
            })
            .await?;
        if operator_pending {
            self.comms
                .complete_operator_message(message.id, receipt.recipient)
                .await?;
        }
        tracing::debug!(
            message_id = %message.id,
            wake_results = receipt.wake_results.len(),
            "Telegram message committed to the session mailbox"
        );
        Ok(())
    }

    /// Python's `is_attached_operator_message`: only the enrolled operator's own direct
    /// conversation, attached to this session, may replace the session's composer.
    async fn attached_operator_message(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
        session_id: Uuid,
    ) -> Result<bool, StoreError> {
        let meta = &message.metadata_json;
        if meta.get("conversation_type").and_then(Value::as_str) != Some("private") {
            return Ok(false);
        }
        let Some(operator) = self.comms.operator_conversation(&channel.name).await? else {
            return Ok(false);
        };
        let Some(conversation_id) = conversation_key(meta) else {
            return Ok(false);
        };
        Ok(operator.session_id == Some(session_id)
            && operator.identity_id.is_some()
            && operator.identity_id == message.identity_id
            && operator.conversation_id == conversation_id)
    }

    /// Python's `_consume_safely` around a feedback send: a failed send is logged and
    /// answered with a generic notice, whose own failure is only logged.
    async fn consume_feedback(&self, channel: &ChannelConfig, message: &CommsMessage, text: &str) {
        if self.feedback(channel, message, text).await.is_ok() {
            return;
        }
        tracing::warn!(message_id = %message.id, "could not process a Telegram action");
        if self
            .feedback(channel, message, ACTION_FAILED)
            .await
            .is_err()
        {
            tracing::warn!(
                message_id = %message.id,
                "could not send Telegram action error feedback"
            );
        }
    }

    /// Python's `_feedback`: a reply in the message's own chat and topic, tied to no session.
    async fn feedback(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
        text: &str,
    ) -> Result<(), AdapterError> {
        self.comms
            .send_message(&channel.name, text, None, reply_destination(message))
            .await
    }
}

/// Python's `CommsMessage.answer_delivery`.
fn answer_delivery(meta: &Value) -> Option<AnswerDelivery> {
    match meta.get("answer_delivery").and_then(Value::as_str) {
        Some("mailbox") => Some(AnswerDelivery::Mailbox),
        Some("responder") => Some(AnswerDelivery::Responder),
        _ => None,
    }
}

/// An agent menu callback or the `/agent` command, which a later port serves.
fn is_agent_menu(message: &CommsMessage) -> bool {
    let action = message
        .metadata_json
        .get("callback_action")
        .and_then(Value::as_str);
    (message.content_type == "callback" && action == Some(AGENT_TARGET_ACTION))
        || command_name(&message.content).as_deref() == Some(AGENT_COMMAND)
}

/// Python's `_command_name`: the casefolded command of a leading `/command@bot` token.
fn command_name(content: &str) -> Option<String> {
    let token = py_strip(content).split(py_isspace).next().unwrap_or("");
    let command = token.strip_prefix('/')?;
    let name = command.split('@').next().unwrap_or("");
    (!name.is_empty()).then(|| casefold(name))
}

/// Python's `_reply_destination`: the inbound chat and, in a forum, its topic thread.
fn reply_destination(message: &CommsMessage) -> Map<String, Value> {
    let meta = &message.metadata_json;
    let mut metadata = Map::new();
    metadata.insert(
        "platform_destination".to_owned(),
        meta.get("chat_id").cloned().unwrap_or(Value::Null),
    );
    if let Some(thread_id) = meta.get("message_thread_id").and_then(string_value) {
        metadata.insert("thread_id".to_owned(), Value::String(thread_id));
    }
    metadata
}

/// Python's `_session_label`: `#N`, else the first eight characters of the session id.
fn session_label(session: &ActionSession) -> String {
    match session.seq_num {
        Some(seq_num) => format!("#{seq_num}"),
        None => {
            let id = session.id.to_string();
            format!("#{}", &id[..8])
        }
    }
}

/// Python's `_same_telegram_chat`: a replied-to post counts only when it went to this chat.
fn same_telegram_chat(source: &CommsMessage, inbound: &CommsMessage) -> bool {
    let destination = source
        .metadata_json
        .get("platform_destination")
        .and_then(string_value);
    let chat_id = inbound.metadata_json.get("chat_id").and_then(string_value);
    destination.is_some() && destination == chat_id
}

/// Python's `is_attached_operator_message` conversation key: `conversation_id`, else
/// `dm:<chat_id>`. `None` where Python's key is a value no operator conversation id equals
/// (a non-string `conversation_id`, or a chat id that is neither text nor an integer).
pub(crate) fn conversation_key(meta: &Value) -> Option<String> {
    let conversation_id = meta.get("conversation_id");
    if truthy(conversation_id) {
        return conversation_id.and_then(Value::as_str).map(str::to_owned);
    }
    match meta.get("chat_id") {
        Some(Value::String(chat_id)) => Some(format!("dm:{chat_id}")),
        Some(Value::Number(chat_id)) if chat_id.is_i64() || chat_id.is_u64() => {
            Some(format!("dm:{chat_id}"))
        }
        _ => None,
    }
}

/// Python's `_string_value`: a string or integer, stripped; `None` when empty or another
/// type.
fn string_value(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(text) => py_strip(text).to_owned(),
        Value::Number(number) if number.is_i64() || number.is_u64() => number.to_string(),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

/// Python's truthiness of an optional JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}
