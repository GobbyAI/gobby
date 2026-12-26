//! Dormant WebSocket chat turn and cleanup. The host supplies resolved identities and effects.

use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;

use chrono::Utc;
use gobby_core::family::websocket::{
    WsClaim, WsConnection, WsConnectionId, WsFrame, WsHandlerError, WsSchedule, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::lifecycle::{LifecycleDecision, LifecycleEvent};
use crate::speech::ChatSpeech;
use crate::turn_hooks::{ContextQueue, TurnHooks, TurnPolicy, response_context};
use crate::turn_output::{STREAM_UNAVAILABLE, TurnStreamError};
use crate::ws_config::{ConfigTarget, LiveConfig, PendingChatConfig};
use crate::ws_heartbeat::{ChatBinding, ChatRuntime, ChatState, LiveConversation, caller_permits};
use crate::ws_lifecycle::{LifecycleCall, blocked_reason, live_provider};

pub(crate) const fn turn_claim(message_type: &'static str) -> WsClaim {
    WsClaim {
        message_type,
        schedule: |_| WsSchedule::OnLoop,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TurnIdentity {
    pub conversation_id: String,
    pub project_id: String,
    pub session_id: String,
}

#[derive(Clone)]
pub struct TurnRequest {
    pub target: TurnIdentity,
    pub request_id: String,
    pub message_id: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub content: String,
    pub content_blocks: Vec<Value>,
    pub pending: Option<PendingChatConfig>,
    pub live_config: Option<LiveConfig>,
    /// Hook context the host sends with the prompt. The stored user message does not hold it.
    pub injected_context: Option<String>,
}

#[derive(Clone)]
pub struct TurnSession {
    pub config: LiveConfig,
    pub message_id: String,
    pub session_ref: String,
    pub current_branch: Option<String>,
    pub worktree_path: Option<String>,
    pub plan_auto_switch: bool,
    pub available_commands: Option<Vec<String>>,
}

pub struct TurnChunk {
    pub content: String,
    pub content_blocks: Vec<Value>,
}

#[derive(Serialize)]
pub struct TurnUsage {
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_input_tokens: Option<u64>,
}

pub struct TurnCompletion {
    pub sdk_session_id: String,
    pub tool_calls_count: u64,
    pub usage: Option<TurnUsage>,
    pub context_window: Option<u64>,
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    Stop,
    Superseded,
    Clear,
    Delete,
    /// The live session is reset before the conversation's next turn.
    Reset,
}

/// This slice uses fixture hosts. Identity lookup is read-only. All other methods
/// receive a resolved, caller-authorized identity.
pub trait TurnHost: Send + Sync {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>>;

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>>;

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>>;

    fn end<'a>(
        &'a self,
        target: &'a TurnIdentity,
        reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>>;

    /// The model the live session runs, when the host knows it.
    fn live_model(&self, _target: &TurnIdentity) -> Option<String> {
        None
    }

    /// The target's tool policy now. The gate asks for every call, because an approval can add
    /// a rule during a turn.
    fn tool_policy(&self, _target: &TurnIdentity) -> TurnPolicy {
        TurnPolicy::default()
    }
}

pub struct TurnOutput<'a> {
    sender: &'a dyn WsSender,
    request: &'a TurnRequest,
    session: &'a TurnSession,
    hooks: &'a TurnHooks,
    text: String,
}

impl TurnOutput<'_> {
    /// Accept an event from the provider that owns this turn.
    pub async fn event(
        &mut self,
        _event: crate::turn_output::TurnEvent,
    ) -> Result<(), WsHandlerError> {
        Ok(())
    }

    /// The turn's hooks, which a client callback can own.
    pub fn hooks(&self) -> TurnHooks {
        self.hooks.clone()
    }

    pub async fn chunk(&mut self, chunk: TurnChunk) -> Result<(), WsHandlerError> {
        self.text.push_str(&chunk.content);
        let mut frame = self.stream_frame(false, &chunk.content);
        frame["content_blocks"] = json!(chunk.content_blocks);
        send(self.sender, frame).await
    }

    fn stream_frame(&self, done: bool, content: &str) -> Value {
        json!({
            "type": "chat_stream", "conversation_id": self.request.target.conversation_id,
            "request_id": self.request.request_id, "message_id": self.session.message_id,
            "content": content, "done": done,
        })
    }

    async fn done(&self, completion: TurnCompletion) -> Result<(), WsHandlerError> {
        let mut frame = self.stream_frame(true, "");
        frame["session_ref"] = json!(self.session.session_ref);
        frame["sdk_session_id"] = json!(completion.sdk_session_id);
        frame["tool_calls_count"] = json!(completion.tool_calls_count);
        if let Some(usage) = completion.usage {
            frame["usage"] = json!(usage);
        }
        send(self.sender, frame).await
    }
}

pub(crate) const PROVIDERS: [&str; 5] = ["claude", "codex", "grok", "droid", "agy"];

/// Who started a turn: a WebSocket connection, or an in-process caller that
/// awaits the turn's end and stops it by dropping that wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnOwner {
    Connection(WsConnectionId),
    Caller,
}

pub(crate) struct ActiveTurn {
    owner: TurnOwner,
    target: TurnIdentity,
    task: JoinHandle<()>,
}

impl ActiveTurn {
    pub(crate) fn is_running_for(&self, target: &TurnIdentity) -> bool {
        self.target == *target && !self.task.is_finished()
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ChatRuntime {
    pub fn with_turn_host(mut self, host: Arc<dyn TurnHost>) -> Self {
        self.turn_host = Some(host);
        self
    }

    pub(crate) async fn handle_turn(
        &self,
        connection: &WsConnection,
        kind: &str,
        frame: &Value,
    ) -> Option<Result<(), WsHandlerError>> {
        if !matches!(
            kind,
            "chat_message" | "stop_chat" | "clear_chat" | "delete_chat"
        ) {
            return None;
        }
        let host = self.turn_host.as_ref()?;
        let result = match kind {
            "chat_message" => self.start_turn(connection, host, frame).await,
            "stop_chat" => self.stop_turn(connection, host.as_ref(), frame).await,
            "clear_chat" => {
                self.clean_turn(connection, host, frame, TurnEnd::Clear)
                    .await
            }
            _ => {
                self.clean_turn(connection, host, frame, TurnEnd::Delete)
                    .await
            }
        };
        Some(result)
    }

    pub(crate) fn live_target(&self, id: &str) -> Option<TurnIdentity> {
        let state = self.state();
        let Some((live, _)) = state.conversations.get(id) else {
            return state
                .active_turns
                .get(id)
                .filter(|turn| !turn.task.is_finished())
                .map(|turn| turn.target.clone());
        };
        Some(TurnIdentity {
            conversation_id: id.to_owned(),
            project_id: live.project_id.clone(),
            session_id: live.session_id.clone(),
        })
    }

    async fn start_turn(
        &self,
        connection: &WsConnection,
        host: &Arc<dyn TurnHost>,
        frame: &Value,
    ) -> Result<(), WsHandlerError> {
        let sender = connection.sender.as_ref();
        let request_id = field(frame, "request_id").unwrap_or_default();
        let provider = field(frame, "provider");
        if provider.is_none() && frame.get("provider").is_some_and(|value| !value.is_null()) {
            return error(sender, request_id, "Invalid provider").await;
        }
        if let Some(provider) = provider
            && !PROVIDERS.contains(&provider)
        {
            return error(
                sender,
                request_id,
                &format!("Invalid provider '{provider}'"),
            )
            .await;
        }
        let content = field(frame, "content").unwrap_or_default();
        let blocks = frame.get("content_blocks").and_then(Value::as_array);
        if (content.trim().is_empty() && blocks.is_none_or(Vec::is_empty))
            || frame.get("attachments").is_some_and(|value| {
                !value.is_null() && value.as_array().is_none_or(|items| !items.is_empty())
            })
        {
            return error(sender, request_id, "Invalid chat content or attachments").await;
        }
        let id = field(frame, "conversation_id")
            .map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
        let lock = self.configuration_lock(&ConfigTarget::Conversation(id.clone()));
        let _guard = lock.lock().await;
        let target = match self.live_target(&id) {
            Some(target) => Some(target),
            None => match host.resolve(&id, None).await {
                Ok(target) => target,
                Err(_) => return error(sender, request_id, "Chat target is unavailable").await,
            },
        };
        let Some(target) = target.filter(|target| {
            permits(connection, frame, &id, target) && self.active_target_matches(target)
        }) else {
            return error(sender, request_id, "Chat target is unavailable").await;
        };
        if !self.pending_project_matches(&id, Some(&target.project_id)) {
            return error(sender, request_id, "Chat target is unavailable").await;
        }
        if let (Some(speech), Some(enabled)) = (
            &self.speech,
            frame.get("tts_enabled").and_then(Value::as_bool),
        ) {
            speech
                .set_speech(connection.id, &target.session_id, enabled)
                .await;
        }
        let request = TurnRequest {
            target,
            request_id: request_id.to_owned(),
            message_id: field(frame, "message_id").map(str::to_owned),
            provider: provider.map(str::to_owned),
            model: field(frame, "model").map(str::to_owned),
            content: content.to_owned(),
            content_blocks: blocks.cloned().unwrap_or_default(),
            pending: self.pending_configuration(&id),
            live_config: self.live_configuration(&id),
            injected_context: None,
        };
        self.start_authorized_turn(connection, host, id, request)
            .await
    }

    async fn start_authorized_turn(
        &self,
        connection: &WsConnection,
        host: &Arc<dyn TurnHost>,
        id: String,
        request: TurnRequest,
    ) -> Result<(), WsHandlerError> {
        let request_id = request.request_id.clone();
        let owner = TurnOwner::Connection(connection.id);
        let sender = Arc::clone(&connection.sender);
        match self.launch_turn(host, id, request, sender, owner).await {
            Ok(_) => Ok(()),
            Err(message) => error(connection.sender.as_ref(), &request_id, &message).await,
        }
    }

    /// Supersedes the conversation's running turn, prepares the new one, records
    /// the live conversation and spawns the stream. The receiver reports a
    /// stream that ran to its end; it closes when the turn is cancelled.
    pub(crate) async fn launch_turn(
        &self,
        host: &Arc<dyn TurnHost>,
        id: String,
        request: TurnRequest,
        sender: Arc<dyn WsSender>,
        owner: TurnOwner,
    ) -> Result<oneshot::Receiver<Result<(), WsHandlerError>>, String> {
        let superseded = match owner {
            TurnOwner::Connection(_) => self.interrupt(&request.target).await,
            // A caller turn never speaks: it stops speech only for a turn it cancels.
            TurnOwner::Caller => {
                let cancelled = self.cancel_turn(&request.target).await;
                if cancelled && let Some(speech) = &self.speech {
                    speech.stop(&request.target.session_id).await;
                }
                cancelled
            }
        };
        if superseded {
            host.end(&request.target, TurnEnd::Superseded).await?;
        }
        // A session the runtime does not hold yet is launched (Python _session_launch.py:310).
        let launched = self
            .state()
            .conversations
            .get(&id)
            .is_none_or(|(live, _)| live.session_id != request.target.session_id);
        let session = host.prepare(&request).await?;
        let lifecycle = self.lifecycle_call(&request.target, &session.config);
        if launched && let Some(lifecycle) = &lifecycle {
            let pending_agent = request
                .pending
                .as_ref()
                .is_some_and(|pending| pending.agent_name.is_some());
            let data = if pending_agent {
                json!({"skip_default_agent_activation": true})
            } else {
                json!({})
            };
            lifecycle.evaluate(LifecycleEvent::SessionStart, data).await;
        }
        let mut state = self.state();
        let hooks = TurnHooks::new(
            self.shared_state(),
            Arc::clone(host),
            self.lifecycle.clone(),
            request.target.clone(),
            live_provider(&session.config).to_owned(),
            context_queue(&mut state, &request.target),
        );
        state.conversations.insert(
            id.clone(),
            (
                LiveConversation {
                    project_id: request.target.project_id.clone(),
                    session_id: request.target.session_id.clone(),
                    last_activity: Utc::now(),
                },
                session.config.clone(),
            ),
        );
        state.pending_configuration.remove(&id);
        let speech = match owner {
            TurnOwner::Connection(connection) => {
                state.connections.insert(
                    connection,
                    ChatBinding {
                        conversation_id: id.clone(),
                        project_id: Some(request.target.project_id.clone()),
                    },
                );
                self.speech.clone()
            }
            TurnOwner::Caller => None,
        };
        let target = request.target.clone();
        let stopped = target.clone();
        let host = Arc::clone(host);
        let (mut ended, receiver) = oneshot::channel();
        let task = tokio::spawn(async move {
            let speech = speech.as_deref();
            let mut run = Box::pin(run_turn(
                host.as_ref(),
                sender.as_ref(),
                speech,
                lifecycle,
                hooks,
                request,
                session,
            ));
            // The stream is polled first, so a completed turn always reports.
            // A caller that stops waiting stops its turn: the stream is dropped
            // before the host is asked to end the turn.
            let result = poll_fn(|cx| match run.as_mut().poll(cx) {
                Poll::Ready(result) => Poll::Ready(Some(result)),
                Poll::Pending if owner == TurnOwner::Caller && ended.poll_closed(cx).is_ready() => {
                    Poll::Ready(None)
                }
                Poll::Pending => Poll::Pending,
            })
            .await;
            match result {
                Some(result) => {
                    let _ = ended.send(result);
                }
                None => {
                    drop(run);
                    let _ = host.end(&stopped, TurnEnd::Stop).await;
                }
            }
        });
        state.active_turns.insert(
            id,
            ActiveTurn {
                owner,
                target,
                task,
            },
        );
        Ok(receiver)
    }

    async fn stop_turn(
        &self,
        connection: &WsConnection,
        host: &dyn TurnHost,
        frame: &Value,
    ) -> Result<(), WsHandlerError> {
        let conversation_id = field(frame, "conversation_id");
        let ids = match conversation_id {
            Some(id) => vec![id.to_owned()],
            None if frame
                .get("conversation_id")
                .is_some_and(|value| !value.is_null()) =>
            {
                return Ok(());
            }
            None => self
                .state()
                .active_turns
                .iter()
                .filter(|(_, turn)| turn.owner == TurnOwner::Connection(connection.id))
                .map(|(id, _)| id.clone())
                .collect(),
        };
        for id in ids {
            let lock = self.configuration_lock(&ConfigTarget::Conversation(id.clone()));
            let _guard = lock.lock().await;
            if conversation_id.is_none()
                && self.state().active_turns.get(&id).is_none_or(|turn| {
                    turn.owner != TurnOwner::Connection(connection.id) || turn.task.is_finished()
                })
            {
                continue;
            }
            let Some(target) = self
                .live_target(&id)
                .filter(|target| permits(connection, frame, &id, target))
            else {
                continue;
            };
            if self.interrupt(&target).await
                && let Err(message) = host.end(&target, TurnEnd::Stop).await
            {
                return error(
                    connection.sender.as_ref(),
                    field(frame, "request_id").unwrap_or_default(),
                    &message,
                )
                .await;
            }
            // Python session_lifecycle.py:59, :68: each stopped conversation is interrupted.
            self.notify_lifecycle(
                &target,
                LifecycleEvent::Interrupt,
                json!({"reason": "user_stop"}),
            )
            .await;
        }
        Ok(())
    }

    async fn clean_turn(
        &self,
        connection: &WsConnection,
        host: &Arc<dyn TurnHost>,
        frame: &Value,
        reason: TurnEnd,
    ) -> Result<(), WsHandlerError> {
        let Some(id) = field(frame, "conversation_id") else {
            return Ok(());
        };
        let lock = self.configuration_lock(&ConfigTarget::Conversation(id.to_owned()));
        let guard = lock.lock_owned().await;
        let session = field(frame, "session_id");
        let target = match self.live_target(id) {
            Some(target) => Some(target),
            None => match host.resolve(id, session).await {
                Ok(target) => target,
                Err(_) => {
                    return error(
                        connection.sender.as_ref(),
                        field(frame, "request_id").unwrap_or_default(),
                        "Chat target is unavailable",
                    )
                    .await;
                }
            },
        };
        let project = target.as_ref().map(|target| target.project_id.as_str());
        let authorized = self.pending_project_matches(id, project)
            && match &target {
                Some(target) => {
                    permits(connection, frame, id, target) && self.active_target_matches(target)
                }
                None => {
                    session.is_none()
                        && selectors_match(frame, None, None)
                        && caller_permits(&connection.caller, None, None)
                }
            };
        let sender = connection.sender.as_ref();
        let request_id = field(frame, "request_id").unwrap_or_default();
        if !authorized {
            return error(sender, request_id, "Chat target is unavailable").await;
        }
        let runtime = self.teardown_handle();
        let host = host.clone();
        let conversation = id.to_owned();
        let task = tokio::spawn(async move {
            let _guard = guard;
            if let Some(target) = target {
                // SessionEnd runs before teardown (Python session_lifecycle.py:134, :180).
                runtime
                    .notify_lifecycle(&target, LifecycleEvent::SessionEnd, json!({}))
                    .await;
                runtime.interrupt(&target).await;
                host.end(&target, reason)
                    .await
                    .inspect_err(|_| tracing::warn!("Chat teardown failed"))?;
            }
            let id = &conversation;
            let mut state = runtime.state();
            state.conversations.remove(id);
            state.tool_contexts.remove(id);
            state.pending_configuration.remove(id);
            state.continuation_sources.remove(id);
            state.unsettled_modes.remove(id);
            state
                .connections
                .retain(|_, binding| binding.conversation_id != *id);
            Ok::<_, String>(())
        });
        if let Err(message) = task
            .await
            .unwrap_or_else(|_| Err("Chat target is unavailable".into()))
        {
            return error(sender, request_id, &message).await;
        }
        let kind = if reason == TurnEnd::Delete {
            "chat_deleted"
        } else {
            "chat_cleared"
        };
        send(sender, json!({"type": kind, "conversation_id": id})).await
    }

    pub(crate) fn pending_project_matches(&self, id: &str, project: Option<&str>) -> bool {
        self.state()
            .pending_configuration
            .get(id)
            .and_then(|config| config.project_id.as_deref())
            .is_none_or(|pending_project| Some(pending_project) == project)
    }

    pub(crate) fn active_target_matches(&self, target: &TurnIdentity) -> bool {
        self.state()
            .active_turns
            .get(&target.conversation_id)
            .is_none_or(|turn| turn.task.is_finished() || turn.target == *target)
    }

    pub(crate) async fn cancel_configured_turn(&self, id: &str, live: &LiveConversation) {
        self.interrupt(&TurnIdentity {
            conversation_id: id.to_owned(),
            project_id: live.project_id.clone(),
            session_id: live.session_id.clone(),
        })
        .await;
    }

    /// Cancels the turn, then stops the session's speech whether or not a turn ran.
    pub(crate) async fn interrupt(&self, target: &TurnIdentity) -> bool {
        let cancelled = self.cancel_turn(target).await;
        if let Some(speech) = &self.speech {
            speech.stop(&target.session_id).await;
        }
        cancelled
    }

    async fn cancel_turn(&self, target: &TurnIdentity) -> bool {
        let active = {
            let mut state = self.state();
            let id = &target.conversation_id;
            if state
                .active_turns
                .get(id)
                .is_none_or(|turn| turn.target != *target)
            {
                return false;
            }
            state.active_turns.remove(id)
        };
        let Some(mut turn) = active else { return false };
        turn.task.abort();
        (&mut turn.task)
            .await
            .is_err_and(|error| error.is_cancelled())
    }

    pub(crate) async fn disconnect_turns(&self, connection: WsConnectionId) {
        let ids: Vec<_> = self
            .state()
            .active_turns
            .iter()
            .filter(|(_, turn)| turn.owner == TurnOwner::Connection(connection))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let lock = self.configuration_lock(&ConfigTarget::Conversation(id.clone()));
            let _guard = lock.lock().await;
            let target = self
                .state()
                .active_turns
                .get(&id)
                .filter(|turn| turn.owner == TurnOwner::Connection(connection))
                .map(|turn| turn.target.clone());
            if let Some(target) = target {
                self.cancel_turn(&target).await;
            }
        }
    }
}

fn field<'a>(frame: &'a Value, name: &str) -> Option<&'a str> {
    frame
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn selectors_match(frame: &Value, project: Option<&str>, session: Option<&str>) -> bool {
    [("project_id", project), ("session_id", session)]
        .into_iter()
        .all(|(name, resolved)| {
            frame.get(name).is_none_or(|value| {
                value.is_null() || value.as_str().is_some_and(|value| Some(value) == resolved)
            })
        })
}

fn permits(connection: &WsConnection, frame: &Value, id: &str, target: &TurnIdentity) -> bool {
    target.conversation_id == id
        && selectors_match(frame, Some(&target.project_id), Some(&target.session_id))
        && caller_permits(
            &connection.caller,
            Some(&target.project_id),
            Some(&target.session_id),
        )
}

/// The queue of tool context owed to `target`'s next prompt. A conversation that was cleared,
/// deleted, reset or switched has no live entry, so it starts with a new queue, and context the
/// old one still drops reaches nobody.
fn context_queue(state: &mut ChatState, target: &TurnIdentity) -> ContextQueue {
    let conversations = &state.conversations;
    state.tool_contexts.retain(|id, (owner, _)| {
        conversations.get(id).is_some_and(|(live, _)| {
            live.project_id == owner.project_id && live.session_id == owner.session_id
        })
    });
    let id = &target.conversation_id;
    if let Some((_, queue)) = state
        .tool_contexts
        .get(id)
        .filter(|(owner, _)| owner == target)
    {
        return Arc::clone(queue);
    }
    let queue = ContextQueue::default();
    state
        .tool_contexts
        .insert(id.clone(), (target.clone(), Arc::clone(&queue)));
    queue
}

async fn run_turn(
    host: &dyn TurnHost,
    sender: &dyn WsSender,
    speech: Option<&dyn ChatSpeech>,
    lifecycle: Option<LifecycleCall>,
    hooks: TurnHooks,
    mut request: TurnRequest,
    session: TurnSession,
) -> Result<(), WsHandlerError> {
    let _stop = hooks.stop_on_drop();
    let id = &request.target.conversation_id;
    send(
        sender,
        json!({"type":"tts_status", "conversation_id":id, "status":"idle"}),
    )
    .await?;
    send(sender, json!({"type":"mode_changed", "conversation_id":id, "mode":session.config.mode.as_str(), "reason":"session_restored"})).await?;
    let mut info = json!({
        "type": "session_info", "conversation_id": id, "request_id": request.request_id,
        "db_session_id": request.target.session_id, "session_ref": session.session_ref,
        "chat_mode": session.config.mode.as_str(), "agent_name": session.config.agent_name,
        "current_branch": session.current_branch, "worktree_path": session.worktree_path,
        "plan_auto_switch": session.plan_auto_switch,
    });
    if let Some(commands) = &session.available_commands {
        info["available_commands"] = json!(commands);
    }
    send(sender, info).await?;
    // BeforeAgent runs before the prompt is sent; a block ends the turn unstreamed. The
    // delivery it reserves stays owed until the host reports the prompt delivered.
    let mut reserved = None;
    let mut agent_context = None;
    if let Some(lifecycle) = &lifecycle {
        let data = json!({"prompt": request.content, "source": lifecycle.source()});
        if let Some(pass) = lifecycle.evaluate(LifecycleEvent::BeforeAgent, data).await {
            if let Some(reason) = blocked_reason(&pass.decision) {
                return error(sender, &request.request_id, &reason).await;
            }
            if let LifecycleDecision::Response(response) = &pass.decision {
                agent_context = response_context(response);
            }
            reserved = pass.prompt_delivery;
        }
    }
    request.injected_context = hooks.carry(agent_context, reserved).await;
    let mut output = TurnOutput {
        sender,
        request: &request,
        session: &session,
        hooks: &hooks,
        text: String::new(),
    };
    let streamed = host.stream(&request, &mut output).await;
    hooks.stop();
    match streamed {
        Ok(completion) => {
            if let Some(speech) = speech
                && !output.text.trim().is_empty()
            {
                speech
                    .final_reply(
                        &request.target.session_id,
                        &session.message_id,
                        &output.text,
                    )
                    .await;
            }
            let done = output.done(completion).await;
            // Stop follows the done frame (Python _stream_events.py:458).
            if let Some(lifecycle) = &lifecycle {
                lifecycle
                    .evaluate(LifecycleEvent::Stop, json!({"reason": "completed"}))
                    .await;
            }
            done
        }
        Err(_) => error(sender, &request.request_id, STREAM_UNAVAILABLE).await,
    }
}

pub(crate) async fn error(
    sender: &dyn WsSender,
    request_id: &str,
    message: &str,
) -> Result<(), WsHandlerError> {
    send(
        sender,
        json!({"type":"error", "code":"ERROR", "message":message, "request_id":request_id}),
    )
    .await
}

async fn send(sender: &dyn WsSender, value: Value) -> Result<(), WsHandlerError> {
    sender
        .send(WsFrame::Text(value.to_string()))
        .await
        .map_err(|_| WsHandlerError)
}
