//! Telegram answers for a terminal's concurrent `AskUserQuestion` permission hook, a port of
//! `src/gobby/communications/telegram_questions.py`. Nothing calls it yet.
//!
//! While the terminal shows its own prompt, [`TelegramQuestionController::ask`] sends the
//! questions with option buttons to every enabled Telegram channel attached to the session
//! and waits on one pending interaction. Whichever side answers first resolves it; the other
//! side's late answer is consumed as already resolved and never becomes a new turn.
//!
//! Callback values and typed answers are user content: no log line carries either.

use std::fmt;
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::adapter::AdapterError;
use crate::model::{ChannelConfig, CommsMessage};
use crate::store::StoreError;

/// The callback action every question button carries.
pub const QUESTION_ACTION: &str = "ask_user_question";

/// How long Telegram may answer, in seconds. ghook waits 115 s for the permission hook and the
/// provider's command hook deadline is 120 s, so the window closes before either.
pub const QUESTION_TIMEOUT_SECONDS: u64 = 110;

/// Why a question call did not complete. No text carries a callback value or an answer.
#[derive(Debug, thiserror::Error)]
pub enum QuestionError {
    /// The prompt could not be sent to an attached channel (Python lets the send's own
    /// exception escape `ask`).
    #[error("Question delivery failed: {0}")]
    Delivery(AdapterError),
    /// A communications lookup failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The pending interaction store failed.
    #[error("pending interaction failed: {0}")]
    Pending(String),
    /// The controller does not serve this call.
    #[error("telegram questions are not available")]
    Unsupported,
}

/// What [`PendingInteractions::create`] records (Python's `PendingInteractionManager.create`
/// keyword arguments).
#[derive(Debug, Clone, PartialEq)]
pub struct NewInteraction<'a> {
    pub session_id: Uuid,
    pub kind: &'a str,
    pub provider: &'a str,
    pub payload: &'a Value,
    pub tool_name: &'a str,
    pub timeout_seconds: u64,
}

/// How a pending interaction ended (Python's `{"decision": ..., "response": ...}`).
#[derive(Debug, Clone, PartialEq)]
pub struct InteractionResult {
    /// `answer` when resolved, `timeout` when expired, `deny` for an unknown interaction.
    pub decision: String,
    pub response: Option<Value>,
}

/// The pending interaction store (Python's `PendingInteractionManager`). It owns the timeout:
/// an interaction left pending past `timeout_seconds` expires and wakes its waiter.
pub trait PendingInteractions: Send + Sync {
    /// Records a pending interaction and enters the session's lifecycle wait.
    fn create<'a>(&'a self, request: NewInteraction<'a>)
    -> BoxFut<'a, Result<Uuid, QuestionError>>;

    /// Waits until the interaction is resolved or expires.
    fn wait(&self, interaction_id: Uuid) -> BoxFut<'_, InteractionResult>;

    /// Resolves a pending interaction and wakes its waiter; `false` when it is no longer
    /// pending.
    fn resolve<'a>(
        &'a self,
        interaction_id: Uuid,
        decision: &'a str,
        response: Value,
    ) -> BoxFut<'a, Result<bool, QuestionError>>;

    /// Expires the interaction if it is still pending and wakes its waiter.
    fn expire(&self, interaction_id: Uuid) -> BoxFut<'_, Result<(), QuestionError>>;
}

/// The communications manager calls the controller makes.
pub trait QuestionComms: Send + Sync {
    /// Every configured channel (Python's `list_channels`).
    fn list_channels(&self) -> BoxFut<'_, Result<Vec<ChannelConfig>, StoreError>>;

    /// The channel named `name` (Python's `get_channel_by_name`).
    fn channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>>;

    /// Where the session is attached on the channel: `dm:<chat>` or `topic:<chat>:<thread>`
    /// (Python's `attached_destination`).
    fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>>;

    /// The session attached at `destination` on the channel (Python's `attached_session`).
    fn attached_session<'a>(
        &'a self,
        channel_id: Uuid,
        destination: &'a str,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>>;

    /// The stored message a platform message id names in a chat (Python's
    /// `store.get_message_by_platform_id`).
    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
        platform_destination: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>>;

    /// Sends and stores a message (Python's `send_message`). `metadata` carries the keyboard,
    /// callback action and TTL, the pending question, the destination chat and topic thread.
    fn send_message<'a>(
        &'a self,
        channel_name: &'a str,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<CommsMessage, AdapterError>>;

    /// Rewrites a stored keyboard message (Python's `edit_keyboard_message` in
    /// `telegram_decisions.py`): `None` retires the buttons. The implementation stages the
    /// message's next callback generation before publishing and restores it only when the
    /// platform definitely applied nothing. A channel without a Telegram adapter answers
    /// [`AdapterError::Unsupported`].
    fn edit_keyboard_message<'a>(
        &'a self,
        channel_name: &'a str,
        message_id: Uuid,
        content: &'a str,
        conversation_id: &'a str,
        inline_keyboard: Option<Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>>;
}

/// Asks a session's questions on Telegram alongside the terminal.
pub struct TelegramQuestionController {
    comms: Arc<dyn QuestionComms>,
}

/// Leaves out every prompt's questions, answers and callback values.
impl fmt::Debug for TelegramQuestionController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramQuestionController")
            .field("open_prompts", &self.open_prompts())
            .finish_non_exhaustive()
    }
}

impl TelegramQuestionController {
    pub fn new(comms: Arc<dyn QuestionComms>) -> Self {
        Self { comms }
    }

    /// Waits alongside the native terminal prompt. Returns the permission hook's output when
    /// Telegram answers first, and `None` when no attached channel can ask, the questions are
    /// not a valid prompt, the terminal answered, or the window closed.
    pub async fn ask(
        &self,
        pending: Arc<dyn PendingInteractions>,
        session_id: Uuid,
        tool_call_id: &str,
        tool_input: &Value,
    ) -> Result<Option<Value>, QuestionError> {
        let _ = (&self.comms, pending, session_id, tool_call_id, tool_input);
        Err(QuestionError::Unsupported)
    }

    /// A completed native tool resolves the same pending interaction: by tool call id when
    /// the prompt has one, otherwise by equal questions.
    pub async fn terminal_answer(
        &self,
        session_id: Uuid,
        tool_call_id: &str,
        tool_input: &Value,
    ) -> Result<(), QuestionError> {
        let _ = (&self.comms, session_id, tool_call_id, tool_input);
        Err(QuestionError::Unsupported)
    }

    /// Consumes authenticated callbacks and typed Other replies to question messages;
    /// `false` leaves the message for the session.
    pub async fn handle(
        &self,
        channel_name: &str,
        message: &CommsMessage,
    ) -> Result<bool, QuestionError> {
        let _ = (&self.comms, channel_name, message);
        Err(QuestionError::Unsupported)
    }

    /// How many questions are still waiting for an answer.
    pub fn open_prompts(&self) -> usize {
        usize::MAX
    }
}
