//! Telegram answers for a terminal's concurrent `AskUserQuestion` permission hook, a port of
//! `src/gobby/communications/telegram_questions.py`. Nothing calls it yet.
//!
//! While the terminal shows its own prompt, [`TelegramQuestionController::ask`] sends the
//! questions with option buttons to every enabled Telegram channel attached to the session
//! and waits on one pending interaction. Whichever side answers first resolves it; the other
//! side's late answer is consumed as already resolved and never becomes a new turn.
//!
//! Callback values and typed answers are user content: no log line carries either.

mod routing;

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::adapter::AdapterError;
use crate::model::{ChannelConfig, CommsMessage};
use crate::store::StoreError;
use crate::telegram_formatting::py_strip;

/// The callback action every question button carries.
pub const QUESTION_ACTION: &str = "ask_user_question";

/// How long Telegram may answer, in seconds. ghook waits 115 s for the permission hook and the
/// provider's command hook deadline is 120 s, so the window closes before either.
pub const QUESTION_TIMEOUT_SECONDS: u64 = 110;

const TELEGRAM: &str = "telegram";
const INTERACTION_KIND: &str = "ask_user";
const INTERACTION_PROVIDER: &str = "claude";
const INTERACTION_TOOL: &str = "AskUserQuestion";

const RESOLVED_TELEGRAM: &str = "This question is resolved.";
const RESOLVED_TERMINAL: &str = "This question is resolved in the terminal.";
const WINDOW_CLOSED: &str = "Telegram answer window closed. Answer in the terminal.";
const CHOOSE_PROMPT: &str = "Choose an option, or choose Other and reply with your answer.";
const ALREADY_RESOLVED: &str = "This question is already resolved.";
const CHOOSE_OTHER: &str = "Choose Other on the question to answer.";
const REPLY_WITH_ANSWER: &str = "Reply with your answer.";
const SELECT_FIRST: &str = "Select an option first.";
const ANSWERED: &str = "Answered.";
const ANSWER_REMAINING: &str = "Answer saved. Answer the remaining questions.";
/// Python's `sent.status != "sent"` failure, without the stored status or any content.
const NOT_SENT: &str = "the question message was not sent";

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

/// One message a prompt was delivered on, and the binding it was delivered under.
struct Delivery {
    channel_id: Uuid,
    channel_name: String,
    message_id: Uuid,
    /// The attached destination as `attached_destination` named it at delivery.
    destination: String,
    chat_id: String,
    thread_id: Option<String>,
}

#[derive(Default)]
struct PromptState {
    answers: Map<String, Value>,
    selected: HashMap<usize, Vec<String>>,
    other: Option<usize>,
    deliveries: Vec<Delivery>,
    resolved: bool,
}

/// One open question (Python's `_QuestionPrompt`). `state` is its per-prompt lock.
struct Prompt {
    session_id: Uuid,
    tool_call_id: String,
    interaction_id: Uuid,
    pending: Arc<dyn PendingInteractions>,
    questions: Vec<Value>,
    state: tokio::sync::Mutex<PromptState>,
}

type Registry = Arc<Mutex<HashMap<Uuid, Arc<Prompt>>>>;

/// The prompt a typed answer names, if still open, and the question message it replies to.
type TypedTarget = (Option<Arc<Prompt>>, Option<CommsMessage>);

fn registry(prompts: &Registry) -> MutexGuard<'_, HashMap<Uuid, Arc<Prompt>>> {
    prompts.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What an inbound answer chose.
enum Choice {
    Index(usize),
    Other,
    Done,
    Text,
    Unknown,
}

/// Asks a session's questions on Telegram alongside the terminal.
pub struct TelegramQuestionController {
    comms: Arc<dyn QuestionComms>,
    prompts: Registry,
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
        Self {
            comms,
            prompts: Arc::default(),
        }
    }

    /// Waits alongside the native terminal prompt. Returns the permission hook's output when
    /// Telegram answers first, and `None` when no attached channel can ask, the questions are
    /// not a valid prompt, the terminal answered, or the window closed.
    ///
    /// However it ends, including when the caller drops the future, the interaction is
    /// expired and every delivered keyboard is retired.
    pub async fn ask(
        &self,
        pending: Arc<dyn PendingInteractions>,
        session_id: Uuid,
        tool_call_id: &str,
        tool_input: &Value,
    ) -> Result<Option<Value>, QuestionError> {
        let mut channels = Vec::new();
        for channel in self.comms.list_channels().await? {
            if channel.enabled && channel.channel_type == TELEGRAM {
                let destination = self
                    .comms
                    .attached_destination(channel.id, session_id)
                    .await?;
                if let Some(destination) = destination {
                    channels.push((channel, destination));
                }
            }
        }
        let Some(questions) = questions(tool_input) else {
            return Ok(None);
        };
        if channels.is_empty() {
            return Ok(None);
        }
        let interaction_id = pending
            .create(NewInteraction {
                session_id,
                kind: INTERACTION_KIND,
                provider: INTERACTION_PROVIDER,
                payload: tool_input,
                tool_name: INTERACTION_TOOL,
                timeout_seconds: QUESTION_TIMEOUT_SECONDS,
            })
            .await?;
        let prompt = Arc::new(Prompt {
            session_id,
            tool_call_id: tool_call_id.to_owned(),
            interaction_id,
            pending,
            questions,
            state: tokio::sync::Mutex::default(),
        });
        registry(&self.prompts).insert(interaction_id, prompt.clone());
        let mut settlement = Settlement {
            comms: self.comms.clone(),
            prompts: self.prompts.clone(),
            prompt: prompt.clone(),
            resolution: WINDOW_CLOSED,
            armed: true,
        };
        let result = match self.deliver_and_wait(&prompt, &channels).await {
            Ok(result) => Ok(outcome(result, tool_input, &mut settlement.resolution)),
            Err(error) => Err(error),
        };
        settlement.settle().await;
        result
    }

    async fn deliver_and_wait(
        &self,
        prompt: &Prompt,
        channels: &[(ChannelConfig, String)],
    ) -> Result<InteractionResult, QuestionError> {
        let (content, keyboard) = {
            let state = prompt.state.lock().await;
            render(prompt, &state)
        };
        for (channel, destination) in channels {
            let (kind, address) = destination.split_once(':').unwrap_or((destination, ""));
            let (chat_id, thread) = address.split_once(':').unwrap_or((address, ""));
            let thread_id = (kind == "topic").then(|| thread.to_owned());
            let mut metadata = Map::new();
            metadata.insert("inline_keyboard".to_owned(), keyboard.clone());
            metadata.insert("callback_action".to_owned(), json!(QUESTION_ACTION));
            metadata.insert(
                "callback_ttl_seconds".to_owned(),
                json!(QUESTION_TIMEOUT_SECONDS),
            );
            metadata.insert(
                "pending_question_id".to_owned(),
                json!(prompt.interaction_id.to_string()),
            );
            metadata.insert("platform_destination".to_owned(), json!(chat_id));
            if let Some(thread_id) = &thread_id {
                metadata.insert("thread_id".to_owned(), json!(thread_id));
            }
            let sent = self
                .comms
                .send_message(&channel.name, &content, Some(prompt.session_id), metadata)
                .await
                .map_err(QuestionError::Delivery)?;
            if sent.status != "sent" {
                return Err(QuestionError::Delivery(AdapterError::Platform(
                    NOT_SENT.to_owned(),
                )));
            }
            prompt.state.lock().await.deliveries.push(Delivery {
                channel_id: channel.id,
                channel_name: channel.name.clone(),
                message_id: sent.id,
                destination: destination.clone(),
                chat_id: chat_id.to_owned(),
                thread_id,
            });
        }
        Ok(prompt.pending.wait(prompt.interaction_id).await)
    }

    /// A completed native tool resolves the same pending interaction: by tool call id when
    /// the prompt has one, otherwise by equal questions.
    pub async fn terminal_answer(
        &self,
        session_id: Uuid,
        tool_call_id: &str,
        tool_input: &Value,
    ) -> Result<(), QuestionError> {
        for prompt in self.snapshot() {
            let matches = if prompt.tool_call_id.is_empty() {
                tool_input
                    .get("questions")
                    .and_then(Value::as_array)
                    .is_some_and(|questions| *questions == prompt.questions)
            } else {
                prompt.tool_call_id == tool_call_id
            };
            if prompt.session_id == session_id && matches {
                let mut state = prompt.state.lock().await;
                if state.resolved {
                    continue;
                }
                let response = json!({"source": "terminal"});
                prompt
                    .pending
                    .resolve(prompt.interaction_id, "answer", response)
                    .await?;
                // Definitive either way: this answer won, or another side already had.
                state.resolved = true;
            }
        }
        Ok(())
    }

    /// Consumes authenticated callbacks and typed Other replies to question messages;
    /// `false` leaves the message for the session.
    pub async fn handle(
        &self,
        channel_name: &str,
        message: &CommsMessage,
    ) -> Result<bool, QuestionError> {
        let meta = &message.metadata_json;
        let callback = match message.content_type.as_str() {
            "callback" => true,
            "text" => false,
            _ => return Ok(false),
        };
        let action = meta.get("callback_action").and_then(Value::as_str);
        if self.open_prompts() == 0
            && action != Some(QUESTION_ACTION)
            && !truthy(meta.get("reply_to_message_id"))
        {
            return Ok(false);
        }
        let Some(channel) = self.comms.channel_by_name(channel_name).await? else {
            return Ok(false);
        };
        if channel.channel_type != TELEGRAM {
            return Ok(false);
        }
        let (prompt, index, choice, source) = if callback {
            if action != Some(QUESTION_ACTION) {
                return Ok(false);
            }
            if meta.get("callback_status").and_then(Value::as_str) != Some("ok") {
                return Ok(true);
            }
            let Some((id, index, choice)) = parse_callback(meta) else {
                return Ok(true);
            };
            (id.and_then(|id| self.prompt(&id)), index, choice, None)
        } else {
            match self.typed_prompt(&channel, message).await? {
                Some((prompt, source)) => (prompt, None, Choice::Text, source),
                None => return Ok(false),
            }
        };
        let Some(prompt) = prompt.filter(|prompt| message.session_id == Some(prompt.session_id))
        else {
            self.feedback(channel_name, message, ALREADY_RESOLVED).await;
            return Ok(true);
        };
        let mut state = prompt.state.lock().await;
        if state.resolved
            || !self
                .bound(&channel, message, &prompt, &state, source.as_ref())
                .await?
        {
            self.feedback(channel_name, message, ALREADY_RESOLVED).await;
            return Ok(true);
        }
        let index = if callback { index } else { state.other };
        let Some(index) = index.filter(|index| *index < prompt.questions.len()) else {
            self.feedback(channel_name, message, CHOOSE_OTHER).await;
            return Ok(true);
        };
        let question = &prompt.questions[index];
        let key = question["question"].as_str().unwrap_or_default().to_owned();
        if state.answers.contains_key(&key) {
            self.feedback(channel_name, message, ALREADY_RESOLVED).await;
            return Ok(true);
        }
        let multi = truthy(question.get("multiSelect"));
        let options = question["options"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        match choice {
            Choice::Other => {
                state.other = Some(index);
                refresh(self.comms.as_ref(), &prompt, &state, None).await;
                self.feedback(channel_name, message, REPLY_WITH_ANSWER)
                    .await;
                return Ok(true);
            }
            Choice::Text => {
                let answer = py_strip(&message.content);
                if answer.is_empty() {
                    return Ok(true);
                }
                state.answers.insert(key, json!(answer));
                state.other = None;
            }
            Choice::Done if multi => {
                let selected = state.selected.get(&index).cloned().unwrap_or_default();
                if selected.is_empty() {
                    self.feedback(channel_name, message, SELECT_FIRST).await;
                    return Ok(true);
                }
                state.answers.insert(key, json!(selected.join(", ")));
            }
            Choice::Index(option) if option < options.len() => {
                let label = options[option]["label"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                if multi {
                    let selected = state.selected.entry(index).or_default();
                    match selected.iter().position(|item| *item == label) {
                        Some(position) => {
                            selected.remove(position);
                        }
                        None => selected.push(label),
                    }
                    let text = if selected.is_empty() {
                        "Selected: none".to_owned()
                    } else {
                        format!("Selected: {}", selected.join(", "))
                    };
                    refresh(self.comms.as_ref(), &prompt, &state, None).await;
                    self.feedback(channel_name, message, &text).await;
                    return Ok(true);
                }
                state.answers.insert(key, json!(label));
            }
            _ => return Ok(true),
        }
        if state.other == Some(index) {
            state.other = None;
        }
        let text = if state.answers.len() == prompt.questions.len() {
            let response = json!({"source": TELEGRAM, "answers": state.answers.clone()});
            let accepted = prompt
                .pending
                .resolve(prompt.interaction_id, "answer", response)
                .await?;
            // Definitive either way: no later tap may change this prompt's answers.
            state.resolved = true;
            if accepted { ANSWERED } else { ALREADY_RESOLVED }
        } else {
            refresh(self.comms.as_ref(), &prompt, &state, None).await;
            ANSWER_REMAINING
        };
        self.feedback(channel_name, message, text).await;
        Ok(true)
    }

    /// The prompt a typed message answers: the question message it replies to, or, after
    /// Other was tapped, the prompt of the session attached to this direct chat. `None` leaves
    /// the message for the session; an inner `None` prompt is a reply to a closed question.
    async fn typed_prompt(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
    ) -> Result<Option<TypedTarget>, QuestionError> {
        let meta = &message.metadata_json;
        let chat_id = meta.get("chat_id").and_then(id_text);
        let reply_id = meta
            .get("reply_to_message_id")
            .filter(|value| truthy(Some(value)))
            .and_then(id_text);
        let source = match (&reply_id, &chat_id) {
            (Some(reply_id), Some(chat_id)) => {
                self.comms
                    .message_by_platform_id(&channel.name, reply_id, chat_id)
                    .await?
            }
            _ => None,
        };
        let interaction = source
            .as_ref()
            .and_then(|source| source.metadata_json.get("pending_question_id"))
            .filter(|value| truthy(Some(value)));
        if let Some(interaction) = interaction {
            let prompt = interaction.as_str().and_then(|id| self.prompt(id));
            return Ok(Some((prompt, source)));
        }
        let Some(chat_id) = chat_id else {
            return Ok(None);
        };
        let attached = self
            .comms
            .attached_session(channel.id, &format!("dm:{chat_id}"))
            .await?;
        for prompt in self.snapshot() {
            if message.session_id == Some(prompt.session_id)
                && attached == Some(prompt.session_id)
                && prompt.state.lock().await.other.is_some()
            {
                return Ok(Some((Some(prompt), None)));
            }
        }
        Ok(None)
    }

    /// Whether the message comes from where the prompt was delivered and the session is still
    /// attached there: the same channel, chat and topic, the callback's own source message and
    /// session when the callback names them, the replied-to question message for a reply, and
    /// the session's current attachment unchanged since delivery.
    async fn bound(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
        prompt: &Prompt,
        state: &PromptState,
        source: Option<&CommsMessage>,
    ) -> Result<bool, QuestionError> {
        if message.channel_id != channel.id {
            return Ok(false);
        }
        let meta = &message.metadata_json;
        let chat_id = meta.get("chat_id").and_then(id_text);
        let thread_id = meta.get("message_thread_id").and_then(id_text);
        let source_id = meta.get("callback_source_id").and_then(Value::as_str);
        if let Some(session) = meta.get("callback_session_id").and_then(Value::as_str)
            && session != prompt.session_id.to_string()
        {
            return Ok(false);
        }
        let delivery = state.deliveries.iter().find(|delivery| {
            same_live_channel(channel, delivery)
                && chat_id.as_deref() == Some(delivery.chat_id.as_str())
                && thread_id == delivery.thread_id
                && source_id.is_none_or(|id| id == delivery.message_id.to_string())
                && source.is_none_or(|source| source.id == delivery.message_id)
        });
        let Some(delivery) = delivery else {
            return Ok(false);
        };
        let current = self
            .comms
            .attached_destination(channel.id, prompt.session_id)
            .await?;
        Ok(current.as_deref() == Some(delivery.destination.as_str()))
    }

    /// Acknowledges an inbound answer without speaking for the session. A failure is
    /// swallowed: the answer is already consumed and must not reach the session as a turn.
    async fn feedback(&self, channel_name: &str, message: &CommsMessage, text: &str) {
        let meta = &message.metadata_json;
        let mut metadata = Map::new();
        metadata.insert(
            "platform_destination".to_owned(),
            meta.get("chat_id").cloned().unwrap_or(Value::Null),
        );
        if let Some(thread_id) = meta
            .get("message_thread_id")
            .filter(|value| !value.is_null())
        {
            metadata.insert("thread_id".to_owned(), thread_id.clone());
        }
        let sent = self
            .comms
            .send_message(channel_name, text, None, metadata)
            .await;
        if sent.is_err() {
            tracing::debug!(message_id = %message.id, "could not acknowledge a question answer");
        }
    }

    fn prompt(&self, id: &str) -> Option<Arc<Prompt>> {
        let id = Uuid::parse_str(id)
            .ok()
            .filter(|uuid| uuid.to_string() == id)?;
        registry(&self.prompts).get(&id).cloned()
    }

    fn snapshot(&self) -> Vec<Arc<Prompt>> {
        registry(&self.prompts).values().cloned().collect()
    }

    /// How many questions are still waiting for an answer.
    pub fn open_prompts(&self) -> usize {
        registry(&self.prompts).len()
    }
}

/// Expires the interaction and retires the keyboards when `ask` ends. The cleanup always runs
/// as its own task, so it finishes even when `ask` is dropped while awaiting it; dropped while
/// still armed (the hook was cancelled before cleanup began), it spawns the same task.
struct Settlement {
    comms: Arc<dyn QuestionComms>,
    prompts: Registry,
    prompt: Arc<Prompt>,
    resolution: &'static str,
    armed: bool,
}

impl Settlement {
    async fn settle(&mut self) {
        self.armed = false;
        let cleanup = tokio::spawn(self.cleanup());
        if cleanup.await.is_err() {
            tracing::debug!(interaction_id = %self.prompt.interaction_id, "question cleanup failed");
        }
    }

    fn cleanup(&self) -> impl Future<Output = ()> + Send + 'static {
        settle(
            self.comms.clone(),
            self.prompts.clone(),
            self.prompt.clone(),
            self.resolution,
        )
    }
}

impl Drop for Settlement {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(self.cleanup());
        }
    }
}

async fn settle(
    comms: Arc<dyn QuestionComms>,
    prompts: Registry,
    prompt: Arc<Prompt>,
    resolution: &'static str,
) {
    registry(&prompts).remove(&prompt.interaction_id);
    let mut state = prompt.state.lock().await;
    state.resolved = true;
    if prompt.pending.expire(prompt.interaction_id).await.is_err() {
        tracing::debug!(interaction_id = %prompt.interaction_id, "could not expire a question");
    }
    refresh(comms.as_ref(), &prompt, &state, Some(resolution)).await;
}

/// Python's hook answer when Telegram won; records which resolution text retires the buttons.
fn outcome(
    result: InteractionResult,
    tool_input: &Value,
    resolution: &mut &'static str,
) -> Option<Value> {
    let response = result.response.unwrap_or(Value::Null);
    let source = response.get("source").and_then(Value::as_str);
    if result.decision != "answer" || source != Some(TELEGRAM) {
        if source == Some("terminal") {
            *resolution = RESOLVED_TERMINAL;
        }
        return None;
    }
    *resolution = RESOLVED_TELEGRAM;
    let mut updated = tool_input.as_object().cloned().unwrap_or_default();
    updated.insert(
        "answers".to_owned(),
        response.get("answers").cloned().unwrap_or(Value::Null),
    );
    Some(json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": {"behavior": "allow", "updatedInput": updated},
        }
    }))
}

/// Replaces the buttons after a partial answer; retires them when `resolution` is given.
/// Only a delivery whose channel is still the same enabled Telegram channel and whose chat or
/// topic is still the session's attachment gets the prompt and answers; any other delivery is
/// retired with the resolution text alone (the window-closed text before resolution), carrying
/// no question or answer. An edit failure is swallowed: the resolution stays authoritative and
/// a stale tap is consumed as resolved.
async fn refresh(
    comms: &dyn QuestionComms,
    prompt: &Prompt,
    state: &PromptState,
    resolution: Option<&str>,
) {
    let (mut content, keyboard) = render(prompt, state);
    if let Some(resolution) = resolution {
        content.push('\n');
        content.push_str(resolution);
    }
    let keyboard = resolution.is_none().then_some(keyboard);
    let retirement = resolution.unwrap_or(WINDOW_CLOSED);
    for delivery in &state.deliveries {
        let attached = still_attached(comms, prompt.session_id, delivery).await;
        let (text, buttons) = if attached {
            (content.as_str(), keyboard.clone())
        } else {
            (retirement, None)
        };
        let edited = comms
            .edit_keyboard_message(
                &delivery.channel_name,
                delivery.message_id,
                text,
                &delivery.chat_id,
                buttons,
            )
            .await;
        if edited.is_err() {
            tracing::debug!(message_id = %delivery.message_id, "could not refresh a question");
        }
    }
}

/// Whether `channel` is the very channel the delivery went out on (same id and name, not a
/// replacement that reuses the name) and is still an enabled Telegram channel.
fn same_live_channel(channel: &ChannelConfig, delivery: &Delivery) -> bool {
    channel.id == delivery.channel_id
        && channel.name == delivery.channel_name
        && channel.enabled
        && channel.channel_type == TELEGRAM
}

/// Whether the delivery's channel is still the same enabled Telegram channel and the session
/// is still attached to the delivery's chat or topic. A failed lookup counts as detached.
async fn still_attached(comms: &dyn QuestionComms, session_id: Uuid, delivery: &Delivery) -> bool {
    let channel = comms.channel_by_name(&delivery.channel_name).await;
    if !matches!(&channel, Ok(Some(channel)) if same_live_channel(channel, delivery)) {
        return false;
    }
    let current = comms
        .attached_destination(delivery.channel_id, session_id)
        .await;
    matches!(&current, Ok(Some(destination)) if *destination == delivery.destination)
}

/// The questions of a valid prompt: one to four, each with a text and two to four labelled
/// options, no two with the same text (Python's `_questions`).
fn questions(tool_input: &Value) -> Option<Vec<Value>> {
    let questions = tool_input.get("questions")?.as_array()?;
    if !(1..=4).contains(&questions.len()) {
        return None;
    }
    let mut texts = Vec::with_capacity(questions.len());
    for question in questions {
        texts.push(question.as_object()?.get("question")?.as_str()?);
        let options = question.get("options")?.as_array()?;
        if !(2..=4).contains(&options.len()) {
            return None;
        }
        let valid = options.iter().all(|option| {
            option.get("label").is_some_and(Value::is_string)
                && option.get("description").is_none_or(Value::is_string)
        });
        if !valid {
            return None;
        }
    }
    texts.sort_unstable();
    texts.dedup();
    (texts.len() == questions.len()).then(|| questions.clone())
}

/// The prompt text and keyboard (Python's `_render`). Button values are spelled as Python's
/// `json.dumps` writes them.
fn render(prompt: &Prompt, state: &PromptState) -> (String, Value) {
    let mut lines = Vec::new();
    let mut keyboard = Vec::new();
    let many = prompt.questions.len() > 1;
    let id = Value::String(prompt.interaction_id.to_string());
    for (index, question) in prompt.questions.iter().enumerate() {
        let prefix = if many {
            format!("{}. ", index + 1)
        } else {
            String::new()
        };
        let text = question["question"].as_str().unwrap_or_default();
        lines.push(format!("{prefix}{text}"));
        if let Some(answer) = state.answers.get(text) {
            lines.push(format!("Answer: {}", answer.as_str().unwrap_or_default()));
            continue;
        }
        let button = |label: String, option: Value| {
            json!({
                "text": format!("{prefix}{label}"),
                "value": format!("[{id}, {index}, {option}]"),
            })
        };
        let selected = state.selected.get(&index);
        let mut row = Vec::new();
        let options = question["options"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        for (option_index, option) in options.iter().enumerate() {
            let label = option["label"].as_str().unwrap_or_default();
            let description = option
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            lines.push(format!("{label}: {description}"));
            let ticked = selected.is_some_and(|selected| selected.iter().any(|s| s == label));
            let mark = if ticked { "✓ " } else { "" };
            row.push(button(format!("{mark}{label}"), json!(option_index)));
        }
        row.push(button("Other".to_owned(), json!("other")));
        if truthy(question.get("multiSelect")) {
            row.push(button("Done".to_owned(), json!("done")));
        }
        keyboard.push(Value::Array(row));
    }
    lines.push(CHOOSE_PROMPT.to_owned());
    (lines.join("\n"), Value::Array(keyboard))
}

/// A callback's `[interaction id, question index, option]`; `None` when it does not parse.
/// Only buttons this controller rendered are honoured, so an option of `"text"` is unknown.
fn parse_callback(meta: &Value) -> Option<(Option<String>, Option<usize>, Choice)> {
    let raw = meta.get("callback_value").and_then(Value::as_str)?;
    let value: Value = serde_json::from_str(raw).ok()?;
    let [id, index, option] = value.as_array()?.as_slice() else {
        return None;
    };
    let index = index.as_u64().and_then(|index| usize::try_from(index).ok());
    let choice = match option {
        Value::String(option) if option == "other" => Choice::Other,
        Value::String(option) if option == "done" => Choice::Done,
        Value::Number(option) => option
            .as_u64()
            .and_then(|option| usize::try_from(option).ok())
            .map_or(Choice::Unknown, Choice::Index),
        _ => Choice::Unknown,
    };
    Some((id.as_str().map(str::to_owned), index, choice))
}

/// A platform id as Python's `str()` spells it; `None` when absent or empty.
fn id_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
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
