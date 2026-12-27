//! Dormant WebSocket chat turn and cleanup. The host supplies resolved identities and effects.

use std::sync::Arc;

use chrono::Utc;
use gobby_core::family::websocket::{
    WsClaim, WsConnection, WsConnectionId, WsFrame, WsHandlerError, WsSchedule, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use crate::lifecycle::LifecycleEvent;
use crate::turn_hooks::{ContextQueue, TurnHooks, TurnPolicy};
pub use crate::turn_output::TurnOutput;
use crate::turn_output::{TurnNotifications, TurnStreamError};
use crate::turn_storage::{TurnMetadata, TurnStore, WriteResult};
use crate::ws_config::{ConfigTarget, LiveConfig, PendingChatConfig};
use crate::ws_heartbeat::{ChatBinding, ChatRuntime, ChatState, LiveConversation, caller_permits};
use crate::ws_lifecycle::{LIFECYCLE_DEADLINE, live_provider};

mod preparation;
mod run;
pub(crate) use preparation::{PendingTurn, TurnDelivery};
use run::{Cancellation, TurnControl, run_turn, signal_cancellation};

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

    /// Bind a storage generation to the prepared native host for this turn.
    fn storage_owner(&self, _target: &TurnIdentity) -> Option<crate::hosts::state::StorageOwner> {
        None
    }

    /// Reports whether preparation started a new native host session.
    fn prepare_with_host_status<'a>(
        &'a self,
        request: &'a TurnRequest,
    ) -> BoxFut<'a, Result<(TurnSession, bool), String>> {
        Box::pin(async move { self.prepare(request).await.map(|session| (session, false)) })
    }

    /// Prepare a Web turn with its requested effort, atomically in native hosts.
    fn prepare_with_effort<'a>(
        &'a self,
        request: &'a TurnRequest,
        _effort: Option<&'a str>,
    ) -> BoxFut<'a, Result<(TurnSession, bool), String>> {
        self.prepare_with_host_status(request)
    }

    /// Select a model on the current host before preparing the Web turn again.
    fn switch_turn_model<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err("Model selection is unavailable".into()) })
    }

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

    /// The host selection to restore if preparation is interrupted before publication.
    fn preparation_selection(&self, _target: &TurnIdentity) -> Option<PreparationSelection> {
        None
    }

    fn cancel_preparation<'a>(
        &'a self,
        target: &'a TurnIdentity,
        _selection: Option<&'a PreparationSelection>,
        _configuration_changed: bool,
    ) -> BoxFut<'a, Result<(), String>> {
        self.end(target, TurnEnd::Stop)
    }

    fn publish_preparation_model<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// The target's tool policy now. The gate asks for every call, because an approval can add
    /// a rule during a turn.
    fn tool_policy(&self, _target: &TurnIdentity) -> TurnPolicy {
        TurnPolicy::default()
    }
}

pub struct PreparationSelection {
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) needs_relaunch: bool,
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
    token: Arc<()>,
    task: JoinHandle<()>,
    cancellation: watch::Sender<Option<Cancellation>>,
    finished: watch::Receiver<()>,
}

impl ActiveTurn {
    pub(crate) fn is_running_for(&self, target: &TurnIdentity) -> bool {
        self.target == *target && !self.task.is_finished()
    }

    pub(crate) fn matches_delivery(&self, target: &TurnIdentity, token: &Arc<()>) -> bool {
        self.is_running_for(target) && Arc::ptr_eq(&self.token, token)
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        signal_cancellation(&self.cancellation, Cancellation::Shutdown);
    }
}

impl ChatRuntime {
    pub fn with_turn_host(mut self, host: Arc<dyn TurnHost>) -> Self {
        self.turn_host = Some(host);
        self
    }

    /// Supply the session database and status sink for native turn storage.
    pub fn with_turn_storage(
        mut self,
        pool: Arc<gobby_core::postgres_pool::Pool>,
        status_sink: Option<gobby_sessions::mutate::StatusSink>,
    ) -> Self {
        self.turn_store = Some(TurnStore::new(pool, status_sink));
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
            if let Some(turn) = state.pending_turns.get(id) {
                return Some(turn.target.clone());
            }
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
        let effort = frame
            .get("reasoning_effort")
            .filter(|value| !value.is_null());
        let effort = match effort {
            Some(value) => match value.as_str().filter(|effort| {
                !effort.is_empty()
                    && effort.len() <= 16
                    && effort.bytes().all(|byte| byte.is_ascii_lowercase())
            }) {
                Some(effort) => Some(effort),
                None => return error(sender, request_id, "Invalid reasoning effort").await,
            },
            None => None,
        };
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
        let guard = lock.clone().lock_owned().await;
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
        if !self.pending_target_matches(&id, Some(&target)) {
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
            injected_context: field(frame, "inject_context").map(str::to_owned),
        };
        self.admit_preparation(
            host,
            request,
            TurnDelivery::new(connection.sender.clone(), Some(connection)),
            &connection.caller,
            effort,
            lock,
        )
        .await;
        drop(guard);
        Ok(())
    }

    /// Supersedes the conversation's running turn, prepares the new one, records
    /// the live conversation and spawns the stream. The receiver reports a
    /// stream that ran to its end; it closes when the turn is cancelled.
    #[cfg(test)]
    pub(crate) async fn launch_turn(
        &self,
        host: &Arc<dyn TurnHost>,
        id: String,
        request: TurnRequest,
        sender: Arc<dyn WsSender>,
        connection: Option<&WsConnection>,
    ) -> Result<oneshot::Receiver<Result<(), WsHandlerError>>, String> {
        debug_assert_eq!(id, request.target.conversation_id);
        let delivery = TurnDelivery::new(sender, connection);
        let owner = delivery.owner();
        self.supersede_running(host.as_ref(), &request.target, owner)
            .await?;
        let launched = self.is_launch(&request.target);
        let prepared = preparation::prepare(host.as_ref(), &request, owner, launched, None).await?;
        let (ended, finished) = oneshot::channel();
        self.launch_selected_turn(host, request, &delivery, None, prepared, &mut Some(ended))
            .await?;
        Ok(finished)
    }

    async fn supersede_running(
        &self,
        host: &dyn TurnHost,
        target: &TurnIdentity,
        owner: TurnOwner,
    ) -> Result<(), String> {
        let superseded = timeout(LIFECYCLE_DEADLINE, async {
            self.cancel_pending_preparation(target, Cancellation::Interrupted)
                .await?;
            let active = match owner {
                TurnOwner::Connection(_) => {
                    let cancelled = self.cancel_running(target, Cancellation::Interrupted).await;
                    if let Some(speech) = &self.speech {
                        speech.stop(&target.session_id).await;
                    }
                    cancelled
                }
                // A caller turn never speaks: it stops speech only for a turn it cancels.
                TurnOwner::Caller => {
                    let cancelled = self.cancel_running(target, Cancellation::Interrupted).await;
                    if cancelled && let Some(speech) = &self.speech {
                        speech.stop(&target.session_id).await;
                    }
                    cancelled
                }
            };
            Ok::<_, String>(active)
        })
        .await
        .map_err(|_| "The previous chat turn is still finishing".to_owned())??;
        if superseded {
            host.end(target, TurnEnd::Superseded).await?;
        }
        Ok(())
    }

    fn is_launch(&self, target: &TurnIdentity) -> bool {
        // A session the runtime does not hold yet is launched (Python _session_launch.py:310).
        self.state()
            .conversations
            .get(&target.conversation_id)
            .is_none_or(|(live, _)| {
                live.project_id != target.project_id || live.session_id != target.session_id
            })
    }

    async fn launch_selected_turn(
        &self,
        host: &Arc<dyn TurnHost>,
        request: TurnRequest,
        delivery: &TurnDelivery,
        effort: Option<&str>,
        prepared: preparation::Prepared,
        ended: &mut Option<oneshot::Sender<Result<(), WsHandlerError>>>,
    ) -> Result<(), String> {
        let id = request.target.conversation_id.clone();
        let sender = delivery.sender.clone();
        let owner = delivery.owner();
        let web = matches!(owner, TurnOwner::Connection(_));
        let preparation::Prepared {
            session,
            host_started,
            launched,
            previous_model,
            selected,
            switch_failed,
            saved_mode,
        } = prepared;
        let selected_model = selected.then_some(request.model.as_deref()).flatten();
        if switch_failed {
            enqueue_direct(
                sender.as_ref(),
                error_frame(
                    &request.request_id,
                    "Failed to switch model. The previous model is still active.",
                ),
            );
        }
        let storage = self
            .turn_store
            .as_ref()
            .map(|store| {
                store
                    .bind(host.as_ref(), &request)
                    .ok_or("Chat target is unavailable")
            })
            .transpose()?;
        let mut selection_written = true;
        if let Some(storage) = &storage
            && (selected_model.is_some() || effort.is_some())
        {
            let write = storage
                .patch(TurnMetadata {
                    model: selected_model,
                    reasoning_effort: effort,
                    ..TurnMetadata::default()
                })
                .await;
            if write == WriteResult::Refused {
                return Err("Chat target is unavailable".into());
            }
            selection_written = write == WriteResult::Written;
        }
        if selection_written
            && let Some(model) = selected_model
            && (host_started || previous_model.as_deref() != Some(model))
            && host
                .publish_preparation_model(&request.target, model)
                .await
                .is_err()
        {
            tracing::warn!("Chat context route persistence failed");
        }
        if selection_written
            && let (Some(old), Some(new)) = (previous_model.as_deref(), selected_model)
            && old != new
        {
            enqueue_direct(
                sender.as_ref(),
                json!({
                    "type": "model_switched", "conversation_id": id,
                    "old_model": old, "new_model": new,
                }),
            );
        }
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
        let token = Arc::new(());
        let hooks = TurnHooks::new(
            self.shared_state(),
            Arc::clone(host),
            self.lifecycle.clone(),
            request.target.clone(),
            live_provider(&session.config).to_owned(),
            context_queue(&mut state, &request.target),
            TurnNotifications::new(
                (!web).then(|| sender.clone()),
                &request,
                session.message_id.clone(),
                token.clone(),
            ),
        );
        if launched || host_started {
            state.provider_modes.remove(&id);
        }
        if launched {
            state.revoke_turn_delivery(&id);
        }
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
        if state.pending_configuration.get(&id).is_some_and(|pending| {
            request.pending.as_ref() == Some(pending)
                && pending
                    .mode
                    .as_deref()
                    .is_none_or(|mode| saved_mode.is_some_and(|saved| saved.as_str() == mode))
        }) {
            state.pending_configuration.remove(&id);
        }
        if let Some(connection) = &delivery.connection {
            state.connections.insert(
                connection.id,
                ChatBinding::for_connection(
                    id.clone(),
                    Some(request.target.project_id.clone()),
                    Some(request.target.session_id.clone()),
                    &connection.caller,
                    &sender,
                ),
            );
        }
        let speech = web.then(|| self.speech.clone()).flatten();
        let target = request.target.clone();
        let stopped = target.clone();
        let host = Arc::clone(host);
        let mut ended = ended.take().expect("turn completion sender is present");
        let (cancellation, interrupted) = watch::channel(None);
        let caller_cancellation = cancellation.clone();
        let (completion, finished) = watch::channel(());
        let task = tokio::spawn(async move {
            let _completion = completion;
            let control = TurnControl {
                owner,
                lifecycle,
                speech,
                storage,
                cancellation: interrupted,
            };
            let run = run_turn(
                host.as_ref(),
                sender.as_ref(),
                control,
                hooks,
                request,
                session,
            );
            tokio::pin!(run);
            let result = tokio::select! {
                biased;
                result = &mut run => result,
                () = ended.closed(), if owner == TurnOwner::Caller => {
                    signal_cancellation(&caller_cancellation, Cancellation::Interrupted);
                    let result = run.await;
                    let _ = host.end(&stopped, TurnEnd::Stop).await;
                    result
                }
            };
            if let Some(result) = result {
                let _ = ended.send(result);
            }
        });
        state.active_turns.insert(
            id,
            ActiveTurn {
                owner,
                target,
                token,
                task,
                cancellation,
                finished,
            },
        );
        Ok(())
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
            None => self.owned_turn_ids(connection.id),
        };
        for id in ids {
            let lock = self.configuration_lock(&ConfigTarget::Conversation(id.clone()));
            let _guard = lock.lock().await;
            if conversation_id.is_none()
                && self.owned_turn_target(&id, connection.id, false).is_none()
            {
                continue;
            }
            let Some(target) = self.live_target(&id).filter(|target| {
                permits(connection, frame, &id, target)
                    && self.active_target_matches(target)
                    && self.pending_target_matches(&id, Some(target))
            }) else {
                continue;
            };
            let cancelled = self.cancel_turn(&target, Cancellation::UserStop).await;
            if let Some(speech) = &self.speech {
                speech.stop(&target.session_id).await;
            }
            let result = match cancelled {
                Ok(true) => host.end(&target, TurnEnd::Stop).await,
                Ok(false) => Ok(()),
                Err(message) => Err(message),
            };
            if let Err(message) = result {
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
        let authorized = self.pending_target_matches(id, target.as_ref())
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
                runtime.interrupt(&target).await?;
                host.end(&target, reason)
                    .await
                    .inspect_err(|_| tracing::warn!("Chat teardown failed"))?;
            }
            let id = &conversation;
            let mut state = runtime.state();
            state.conversations.remove(id);
            state.provider_modes.remove(id);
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

    pub(crate) fn pending_target_matches(&self, id: &str, target: Option<&TurnIdentity>) -> bool {
        self.state()
            .pending_configuration
            .get(id)
            .is_none_or(|config| {
                config
                    .project_id
                    .as_deref()
                    .is_none_or(|project| target.is_some_and(|target| target.project_id == project))
                    && config
                        .reset_plan_target
                        .as_ref()
                        .is_none_or(|reset| Some(reset) == target)
            })
    }

    pub(crate) fn active_target_matches(&self, target: &TurnIdentity) -> bool {
        let state = self.state();
        let id = &target.conversation_id;
        state
            .pending_turns
            .get(id)
            .is_none_or(|turn| turn.target == *target)
            && state
                .active_turns
                .get(id)
                .is_none_or(|turn| turn.task.is_finished() || turn.target == *target)
    }

    pub(crate) async fn cancel_configured_turn(
        &self,
        id: &str,
        live: &LiveConversation,
    ) -> Result<(), String> {
        self.interrupt(&TurnIdentity {
            conversation_id: id.to_owned(),
            project_id: live.project_id.clone(),
            session_id: live.session_id.clone(),
        })
        .await
        .map(|_| ())
    }

    pub(crate) async fn interrupt_preparation(&self, target: &TurnIdentity) -> Result<(), String> {
        self.cancel_pending_preparation(target, Cancellation::Interrupted)
            .await
            .map(|_| ())
    }

    /// Cancels the turn, then stops the session's speech whether or not a turn ran.
    pub(crate) async fn interrupt(&self, target: &TurnIdentity) -> Result<bool, String> {
        let cancelled = self.cancel_turn(target, Cancellation::Interrupted).await;
        if let Some(speech) = &self.speech {
            speech.stop(&target.session_id).await;
        }
        cancelled
    }

    async fn cancel_turn(
        &self,
        target: &TurnIdentity,
        reason: Cancellation,
    ) -> Result<bool, String> {
        let pending = self.cancel_pending_preparation(target, reason).await?;
        Ok(self.cancel_running(target, reason).await || pending)
    }

    async fn cancel_running(&self, target: &TurnIdentity, reason: Cancellation) -> bool {
        let id = &target.conversation_id;
        let (mut finished, was_running) = {
            let state = self.state();
            let Some(turn) = state
                .active_turns
                .get(id)
                .filter(|turn| turn.target == *target)
            else {
                return false;
            };
            let was_running = !turn.task.is_finished();
            signal_cancellation(&turn.cancellation, reason);
            (turn.finished.clone(), was_running)
        };
        let _ = finished.changed().await;
        let mut state = self.state();
        if state
            .active_turns
            .get(id)
            .is_some_and(|turn| turn.finished.same_channel(&finished))
        {
            state.active_turns.remove(id);
        }
        was_running
    }

    pub(crate) async fn disconnect_turns(&self, connection: WsConnectionId) {
        for id in self.owned_turn_ids(connection) {
            let lock = self.configuration_lock(&ConfigTarget::Conversation(id.clone()));
            let _guard = lock.lock().await;
            if let Some(target) = self.owned_turn_target(&id, connection, true)
                && self
                    .cancel_turn(&target, Cancellation::Interrupted)
                    .await
                    .is_err()
            {
                tracing::warn!("Chat preparation cleanup failed on disconnect");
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

fn chat_error_frame(request: &TurnRequest, message_id: &str, code: &str, message: &str) -> Value {
    json!({
        "type": "chat_error", "request_id": request.request_id,
        "conversation_id": request.target.conversation_id, "message_id": message_id,
        "error": message, "code": code,
    })
}

pub(crate) async fn error(
    sender: &dyn WsSender,
    request_id: &str,
    message: &str,
) -> Result<(), WsHandlerError> {
    send(sender, error_frame(request_id, message)).await
}

fn error_frame(request_id: &str, message: &str) -> Value {
    json!({"type":"error", "code":"ERROR", "message":message, "request_id":request_id})
}

fn enqueue_direct(sender: &dyn WsSender, frame: Value) {
    drop(sender.send(WsFrame::Text(frame.to_string())));
}

pub(crate) async fn send(sender: &dyn WsSender, value: Value) -> Result<(), WsHandlerError> {
    sender
        .send(WsFrame::Text(value.to_string()))
        .await
        .map_err(|_| WsHandlerError)
}
