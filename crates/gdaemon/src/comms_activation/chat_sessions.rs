//! Answers the responder's messages in persistent chat sessions (Python's
//! `ChatSessionCommsBackend`, `src/gobby/communications/chat_backend.py`). Dormant until the
//! daemon runs the responder.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_ai::llm::{ChatCandidate, chat_candidates};
use gobby_chat::caller_turn::{CallerReset, CallerTurn, CallerTurnEnd};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_comms::attachment_send::positive_setting;
use gobby_comms::responder::{BackendError, BackendReply, ResponderBackend, ResponderContext};
use gobby_core::admission::{Caller, Confinement, py_strip};
use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::family::websocket::{WsFrame, WsSendRefused, WsSender};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::SessionLock;
use gobby_sessions::register::{WebChatRegistration, register_web_chat_in};
use serde_json::json;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use super::chat_backend::{ChatComms, turn_content, while_typing};
use super::chat_comms::TelegramReplyVoice;
pub use super::chat_comms::{
    TelegramReplySpeech, TelegramReplySpeechError, TelegramVoiceDelivery, TelegramVoiceNote,
};
use super::chat_transport::ChatReplyTransport;
use super::inbound_store::PERSONAL_PROJECT;
use crate::front_door::sessions::current_chat_policy;

/// The answer when a chat's turn could not be stopped. The chat stays the conversation's own.
pub const NOT_RESET: &str = "The conversation could not be reset. Please try again.";
const NO_AGENT: &str =
    "Configure responder.agent with an enabled agent definition before sending messages.";
const HELP: &str = "Commands: /new, /reset, /stop, /status, /agent, /help";
const STILL_RUNNING: &str = "The active turn has not stopped yet. Please try again.";
/// Seconds a command waits for a stopped turn to end. The channel reads nothing meanwhile.
const STOP_LIMIT_KEY: &str = "communications.chat_stop_timeout_seconds";

/// What the backend runs its chats with.
pub struct ChatSessionParts {
    pub runtime: Arc<ChatRuntime>,
    pub comms: Arc<dyn ChatComms>,
    pub pool: Arc<Pool>,
    pub machine_id: Uuid,
    pub config: watch::Receiver<ConfigEpoch>,
}

/// One chat for each comms session, found again until the daemon stops.
pub struct ChatSessionBackend {
    telegram_voice: Option<Arc<TelegramReplyVoice>>,
    parts: ChatSessionParts,
    conversations: Mutex<HashMap<Uuid, Arc<Conversation>>>,
}

#[derive(Default)]
struct Conversation {
    /// Held while a chat is stored or ended, never while a turn runs.
    chat: tokio::sync::Mutex<ChatSlot>,
    running: Mutex<Option<Running>>,
}

#[derive(Default)]
struct ChatSlot {
    open: Option<WebChat>,
    /// An unsaved Plan on reset restricts the first successful successor turn.
    require_plan: bool,
}

/// A stored `web_chat` session. Its id is also the runtime's conversation.
#[derive(Clone, Copy)]
struct WebChat {
    session: Uuid,
    project: Uuid,
}

#[derive(Clone)]
struct Running {
    transport: Arc<ChatReplyTransport>,
    stop: Arc<Notify>,
    /// Closes when the chat runtime has let go of the turn.
    held: watch::Receiver<()>,
}

/// A turn's frames, taken only under the lease the turn started with. The runtime sends them from
/// a task of its own.
struct TurnSink {
    transport: Arc<ChatReplyTransport>,
    capture: FenceCapture,
    _held: watch::Sender<()>,
}

/// Silences and forgets the turn when it ended or its future was dropped.
struct Ongoing {
    conversation: Arc<Conversation>,
    transport: Arc<ChatReplyTransport>,
}

/// What the runtime runs a chat's turn with. One result serves the stored row, the turn and
/// `/status`.
struct Binding {
    provider: String,
    model: Option<String>,
}

/// Why no turn ran, for the error frame.
struct Refused(String);

impl ChatSessionBackend {
    pub fn new(parts: ChatSessionParts) -> Self {
        Self {
            telegram_voice: None,
            parts,
            conversations: Mutex::default(),
        }
    }

    /// Supplies the speech and attachment ports for completed Telegram replies.
    pub fn with_telegram_speech(
        mut self,
        speech: Arc<dyn TelegramReplySpeech>,
        delivery: Arc<dyn TelegramVoiceDelivery>,
    ) -> Self {
        self.telegram_voice = Some(Arc::new(TelegramReplyVoice::new(speech, delivery)));
        self
    }

    fn conversations(&self) -> MutexGuard<'_, HashMap<Uuid, Arc<Conversation>>> {
        self.conversations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The conversation of the message's comms session, if a message ran in it before.
    fn known(&self, context: &ResponderContext) -> Option<Arc<Conversation>> {
        let session = context.message.session_id?;
        self.conversations().get(&session).cloned()
    }

    async fn turn(&self, context: ResponderContext) -> Result<Option<String>, BackendError> {
        let Some(agent) = setting(&context, "agent") else {
            return Ok(Some(NO_AGENT.into()));
        };
        let parts = &self.parts;
        let capture =
            FenceCapture::current_for(&parts.pool).unwrap_or_else(|| parts.pool.capture_fence());
        let transport = Arc::new(
            ChatReplyTransport::new(Arc::clone(&parts.comms), context.clone())
                .with_telegram_voice(self.telegram_voice.clone()),
        );
        let (holder, held) = watch::channel(());
        let sink: Arc<dyn WsSender> = Arc::new(TurnSink {
            transport: Arc::clone(&transport),
            capture,
            _held: holder,
        });
        let project = match setting(&context, "project_id") {
            Some(id) => Uuid::parse_str(id).ok(),
            None => Some(PERSONAL_PROJECT),
        };
        let (Some(project), Some(session)) = (project, context.message.session_id) else {
            tracing::warn!(message = %context.message.id, "a chat turn has no project or session");
            return failed(sink.as_ref(), "").await;
        };
        let conversation = Arc::clone(self.conversations().entry(session).or_default());
        let running = Running {
            transport: Arc::clone(&transport),
            stop: Arc::default(),
            held,
        };
        let stop = Arc::clone(&running.stop);
        let (chat, binding, require_plan, _ongoing) = {
            let mut slot = conversation.chat.lock().await;
            if slot.open.is_some_and(|chat| chat.project != project)
                && !self.end(&conversation, &mut slot).await
            {
                return Ok(Some(NOT_RESET.into()));
            }
            let (chat, binding) = match slot.open {
                Some(chat) => (chat, self.binding(chat, &context)),
                None => match self.store(project, &context).await {
                    Ok(stored) => stored,
                    Err(error) => {
                        tracing::warn!(message = %context.message.id, %error, "could not store a chat");
                        return failed(sink.as_ref(), "").await;
                    }
                },
            };
            slot.open = Some(chat);
            *conversation.running() = Some(running);
            let ongoing = Ongoing {
                conversation: Arc::clone(&conversation),
                transport: Arc::clone(&transport),
            };
            (chat, binding, slot.require_plan, ongoing)
        };
        let mode = if require_plan {
            "plan"
        } else {
            setting(&context, "chat_mode").unwrap_or("normal")
        };
        let ended = tokio::select! {
            biased;
            () = stop.notified() => return Err(BackendError),
            ended = self.run(chat, binding, agent, mode, &context, &sink) => ended,
        };
        match ended {
            // A stopped turn answered nothing.
            _ if transport.is_stopped() => Err(BackendError),
            Ok(Some(CallerTurnEnd::Finished)) => {
                // Reset may be holding this lock while waiting for this turn.
                // In that case leave the restriction in place for its successor.
                if require_plan
                    && transport.answered()
                    && let Ok(mut slot) = conversation.chat.try_lock()
                    && slot.open.is_some_and(|open| open.session == chat.session)
                    && conversation
                        .running()
                        .as_ref()
                        .is_some_and(|running| Arc::ptr_eq(&running.transport, &transport))
                {
                    slot.require_plan = false;
                }
                Ok(None)
            }
            Ok(Some(CallerTurnEnd::Interrupted)) => {
                let frame = json!({
                    "type": "chat_stream", "content": "", "done": true, "interrupted": true,
                });
                let _ = sink.send(WsFrame::Text(frame.to_string())).await;
                Err(BackendError)
            }
            Ok(None) => Err(BackendError),
            Err(Refused(message)) => failed(sink.as_ref(), &message).await,
        }
    }

    /// Runs the message in its chat. `None` is a turn whose frames were not taken.
    async fn run(
        &self,
        chat: WebChat,
        binding: Binding,
        agent: &str,
        mode: &str,
        context: &ResponderContext,
        sink: &Arc<dyn WsSender>,
    ) -> Result<Option<CallerTurnEnd>, Refused> {
        let ChatSessionParts { runtime, comms, .. } = &self.parts;
        let (id, project) = (chat.session.to_string(), chat.project.to_string());
        let caller = caller(chat);
        runtime
            .configure_caller_conversation(&caller, &id, mode, agent, &project)
            .await
            .map_err(Refused)?;
        let turn = async {
            let content = turn_content(comms.as_ref(), context).await;
            let content = content.map_err(|error| {
                tracing::warn!(message = %context.message.id, %error, "could not read a chat turn's context");
                Refused(String::new())
            })?;
            let turn = CallerTurn {
                conversation_id: id.clone(),
                request_id: context.message.id.to_string(),
                content,
                provider: Some(binding.provider),
                model: binding.model,
                project_id: Some(project.clone()),
            };
            let ended = runtime.run_caller_turn(&caller, turn, Arc::clone(sink));
            Ok::<_, Refused>(ended.await.ok())
        };
        while_typing(comms.as_ref(), context, turn).await
    }

    fn binding(&self, chat: WebChat, context: &ResponderContext) -> Binding {
        let default = self.default_candidate();
        let default = default.as_ref();
        let (provider, model) = self.parts.runtime.resolve_caller_binding(
            &caller(chat),
            &chat.session.to_string(),
            setting(context, "provider"),
            setting(context, "model"),
            default.map(|entry| (entry.provider.as_str(), Some(entry.model.as_str()))),
        );
        Binding { provider, model }
    }

    fn default_candidate(&self) -> Option<ChatCandidate> {
        const KEY: &str = "chat.candidates";
        let config = self.parts.config.borrow();
        let configured = config.active_values.get(KEY);
        let configured = configured.or_else(|| exact_key_default(KEY))?;
        chat_candidates(configured).into_iter().next()
    }

    /// The contract gives the key a positive default, so the fallback is never used.
    fn stop_limit(&self) -> Duration {
        let seconds = positive_setting(&self.parts.config.borrow(), STOP_LIMIT_KEY);
        Duration::from_secs(seconds.unwrap_or_default())
    }

    /// Stores a new chat in the project.
    async fn store(
        &self,
        project: Uuid,
        context: &ResponderContext,
    ) -> Result<(WebChat, Binding), TransactionError> {
        let binding = self.binding(no_chat(project), context);
        let model = binding.model.as_deref();
        let policy = current_chat_policy(self.parts.config.clone())();
        let registration = WebChatRegistration {
            machine_id: self.parts.machine_id,
            project_id: project,
            source: &binding.provider,
            model,
            is_local: model
                .is_some_and(|model| model.to_ascii_lowercase().starts_with("endpoint:")),
            sandbox_policy_hash: &policy,
        };
        let sequence = SessionLock::Sequence(project);
        let session = self
            .parts
            .pool
            .fenced_transaction(Some(&sequence), async |tx| {
                register_web_chat_in(tx, registration).await
            })
            .await?;
        Ok((WebChat { session, project }, binding))
    }

    /// Ends the conversation's chat and waits until its turn has ended. Whether it did; if not, the
    /// chat stays.
    async fn end(&self, conversation: &Conversation, slot: &mut ChatSlot) -> bool {
        let Some(chat) = slot.open else {
            return true;
        };
        let (caller, id) = (caller(chat), chat.session.to_string());
        let reset = || {
            self.parts
                .runtime
                .reset_caller_conversation_with_outcome(&caller, &id)
        };
        let running = conversation.running().clone();
        if let Some(running) = &running {
            running.transport.stop();
        }
        let mut ended = reset().await;
        slot.require_plan |= matches!(ended, Ok(CallerReset::ResetWithUnsavedPlan));
        if let Some(running) = running {
            // The reset stops a launched turn. One that was not launched yet hears the signal, and
            // the second reset ends what it may have launched in between.
            let stopped = running.stop(self.stop_limit()).await;
            let after_stop = reset().await;
            slot.require_plan |= matches!(after_stop, Ok(CallerReset::ResetWithUnsavedPlan));
            ended = ended.and(after_stop);
            if !stopped {
                ended = Err("its turn goes on".into());
            }
        }
        if let Err(error) = &ended {
            tracing::warn!(session = %chat.session, %error, "a chat could not be reset");
            return false;
        }
        slot.open = None;
        true
    }

    async fn start_over(&self, context: ResponderContext, done: &str) -> String {
        if let Some(conversation) = self.known(&context) {
            let mut open = conversation.chat.lock().await;
            if !self.end(&conversation, &mut open).await {
                return NOT_RESET.into();
            }
        }
        done.into()
    }
}

impl ResponderBackend for ChatSessionBackend {
    fn run_turn(&self, context: ResponderContext) -> BackendReply<'_> {
        Box::pin(self.turn(context))
    }

    fn new_session(&self, context: ResponderContext) -> BackendReply<'_> {
        Box::pin(async move {
            let text = self.start_over(context, "Started a new conversation.");
            Ok(Some(text.await))
        })
    }

    fn reset_session(&self, context: ResponderContext) -> BackendReply<'_> {
        Box::pin(async move {
            let text = self.start_over(context, "Conversation reset.");
            Ok(Some(text.await))
        })
    }

    fn stop_turn(&self, context: ResponderContext) -> BackendReply<'_> {
        Box::pin(async move {
            let conversation = self.known(&context);
            let running = conversation.and_then(|conversation| conversation.running().clone());
            let text = match running {
                None => "No active turn.",
                Some(running) if running.stop(self.stop_limit()).await => {
                    "Stopped the active turn."
                }
                Some(_) => STILL_RUNNING,
            };
            Ok(Some(text.into()))
        })
    }

    fn status(&self, context: ResponderContext) -> BackendReply<'_> {
        Box::pin(async move {
            let (mut chat, mut state) = (None, "idle");
            if let Some(conversation) = self.known(&context) {
                chat = conversation.chat.lock().await.open;
                if conversation.running().is_some() {
                    state = "active";
                }
            }
            let chat = chat.unwrap_or_else(|| no_chat(PERSONAL_PROJECT));
            let Binding { provider, model } = self.binding(chat, &context);
            let model = model.as_deref().unwrap_or("provider default");
            Ok(Some(format!(
                "Responder {state}. Provider: {provider}. Model: {model}."
            )))
        })
    }

    fn help(&self, _: ResponderContext) -> BackendReply<'_> {
        Box::pin(async { Ok(Some(HELP.into())) })
    }
}

impl Conversation {
    fn running(&self) -> MutexGuard<'_, Option<Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Running {
    /// Stops the turn without another word in the conversation. Whether it ended within `limit`.
    async fn stop(&self, limit: Duration) -> bool {
        self.transport.stop();
        self.stop.notify_one();
        let mut held = self.held.clone();
        let ended = async { while held.changed().await.is_ok() {} };
        tokio::time::timeout(limit, ended).await.is_ok()
    }
}

impl WsSender for TurnSink {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        // Taken in during this call, because the runtime may drop the receipt.
        let taken = self.transport.send(frame);
        Box::pin(async move {
            if !self.capture.is_current() {
                return Err(WsSendRefused);
            }
            self.capture.clone().scope(taken).await
        })
    }

    fn close(&self, code: u16, reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.transport.close(code, reason)
    }
}

impl Drop for Ongoing {
    fn drop(&mut self) {
        self.transport.stop();
        let mut running = self.conversation.running();
        if running
            .as_ref()
            .is_some_and(|running| Arc::ptr_eq(&running.transport, &self.transport))
        {
            *running = None;
        }
    }
}

/// The narrowest caller the runtime takes: one chat in its project. Built for each call from the
/// backend's own entry, and given to nothing but that runtime.
fn caller(chat: WebChat) -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: "comms-responder".into(),
        project_id: chat.project.to_string(),
        session_id: Some(chat.session.to_string()),
        run_id: None,
        expires_at: i64::MAX,
    })
}

/// Stands for the chat a conversation does not have yet. The runtime holds none with this id.
fn no_chat(project: Uuid) -> WebChat {
    WebChat {
        session: Uuid::nil(),
        project,
    }
}

/// Tells the conversation that its turn failed, unless something was told already.
async fn failed(sink: &dyn WsSender, message: &str) -> Result<Option<String>, BackendError> {
    let frame = json!({"type": "error", "message": message}).to_string();
    let _ = sink.send(WsFrame::Text(frame)).await;
    Err(BackendError)
}

fn setting<'a>(context: &'a ResponderContext, key: &str) -> Option<&'a str> {
    let value = context.responder_config.get(key)?.as_str()?;
    Some(py_strip(value)).filter(|value| !value.is_empty())
}
