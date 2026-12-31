//! Dormant claims for WebSocket session observation and continuation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use chrono::Utc;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaim, WsConnection, WsConnectionId, WsFrame, WsHandlerError, WsSchedule,
};
use gobby_core::route_family::BoxFut;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::ws_config::{ChatMode, LiveConfig};
use crate::ws_heartbeat::{ChatRuntime, LiveConversation, caller_permits};
use crate::ws_turn::TurnIdentity;

pub(crate) const fn observe_claim(message_type: &'static str) -> WsClaim {
    WsClaim {
        message_type,
        schedule: |_| WsSchedule::OnLoop,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedSessionType {
    Terminal,
    WebChat,
    Other,
}

/// Metadata from the scoped session and usage readers.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ObserveMetadata {
    #[serde(rename = "ref")]
    pub reference: String,
    pub status: String,
    pub source: String,
    pub chat_mode: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub git_branch: Option<String>,
    pub agent_name: Option<String>,
    pub agent_run_id: Option<String>,
    pub workflow_name: Option<String>,
    pub can_proxy_attach: bool,
    pub usage_input_tokens: u64,
    pub usage_output_tokens: u64,
    pub usage_cache_creation_tokens: u64,
    pub usage_cache_read_tokens: u64,
    pub context_window: Option<u64>,
    pub context_used_tokens: Option<u64>,
    pub context_usage_ratio: Option<f64>,
    pub context_usage_confidence: Option<String>,
    pub context_usage_source: Option<String>,
    pub last_prompt_input_tokens: Option<u64>,
    pub last_prompt_uncached_input_tokens: Option<u64>,
    pub last_prompt_cache_creation_tokens: Option<u64>,
    pub last_prompt_cache_read_tokens: Option<u64>,
    pub last_completion_output_tokens: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct ObservedSession {
    pub project_id: String,
    pub session_type: ObservedSessionType,
    pub external_id: Option<String>,
    /// Set by the host from verified machine ownership. Unknown ownership is false.
    pub locally_owned: bool,
    pub metadata: ObserveMetadata,
}

/// Check a stored session against the authenticated observation scope.
pub fn permits_observed_session(caller: &Caller, project: &str, session: &str) -> bool {
    caller_permits(caller, Some(project), Some(session))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationBinding {
    pub session_id: String,
    pub project_id: String,
    pub external_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackContext {
    Auto,
    Summary,
    Handoff,
    None,
}

impl FallbackContext {
    fn from_frame(frame: &Value) -> Self {
        match field(frame, "fallback_context").or_else(|| field(frame, "fallbackContext")) {
            Some("summary") => Self::Summary,
            Some("handoff") => Self::Handoff,
            Some("none") => Self::None,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContinueRequest<'a> {
    pub source_session_id: &'a str,
    pub conversation_id: &'a str,
    pub project_id: &'a str,
    pub existing_session_id: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    pub chat_mode: Option<&'a str>,
    pub fallback_context: FallbackContext,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ContinuedSession {
    pub session_id: String,
    pub reference: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub mode: Option<ChatMode>,
    pub resumed: bool,
    pub resume_notice: Option<String>,
    /// Private carryover for the destination's next provider turn.
    pub injected_context: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CliMessage<'a> {
    pub session_id: &'a str,
    pub attached_origin: Option<&'a str>,
    pub content: &'a str,
    pub client_message_id: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliDelivery {
    Queued,
    Delivered { method: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliReceipt {
    pub message_id: String,
    pub delivery: CliDelivery,
}

#[derive(Debug)]
pub struct ObserveError {
    pub code: &'static str,
    pub message: String,
}

impl ObserveError {
    fn input(message: impl Into<String>) -> Self {
        Self {
            code: "ERROR",
            message: message.into(),
        }
    }

    fn refused() -> Self {
        Self {
            code: "FORBIDDEN",
            message: "Session observation is outside the caller's scope".into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            code: "NOT_FOUND",
            message: message.into(),
        }
    }

    fn terminal_only(kind: &str) -> Self {
        Self {
            code: "UNSUPPORTED_SESSION_TYPE",
            message: format!("{kind} only supports terminal sessions"),
        }
    }
}

/// Caller-bound host operations for the dormant claims. Implementations must
/// recheck scope at effect time. Session reads treat foreign rows as absent.
pub trait ObserveHost: Send + Sync {
    fn session<'a>(
        &'a self,
        caller: &'a Caller,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<ObservedSession>, ObserveError>>;

    /// Replace only this connection's observation subscriptions.
    fn bind<'a>(
        &'a self,
        caller: &'a Caller,
        connection: WsConnectionId,
        previous: Option<&'a ObservationBinding>,
        next: Option<&'a ObservationBinding>,
    ) -> BoxFut<'a, Result<(), ObserveError>>;

    /// Drop this closed connection's subscriptions. Repeated calls have no effect.
    fn unbind_connection(&self, connection: WsConnectionId);

    fn resume_blocked<'a>(
        &'a self,
        caller: &'a Caller,
        source_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, ObserveError>>;

    /// Release a verified local source before resuming it. Safe to repeat if resume fails.
    fn release_source<'a>(
        &'a self,
        caller: &'a Caller,
        source_id: &'a str,
    ) -> BoxFut<'a, Result<(), ObserveError>>;

    /// Atomically check the destination's scope and identity before opening or reusing it.
    /// An existing session ID must be retained.
    fn continue_session<'a>(
        &'a self,
        caller: &'a Caller,
        request: ContinueRequest<'a>,
    ) -> BoxFut<'a, Result<ContinuedSession, ObserveError>>;

    fn prepare_cli_attachments<'a>(
        &'a self,
        caller: &'a Caller,
        session_id: &'a str,
        content: &'a str,
        attachments: &'a [Value],
    ) -> BoxFut<'a, Result<String, ObserveError>>;

    fn send_cli<'a>(
        &'a self,
        caller: &'a Caller,
        message: CliMessage<'a>,
    ) -> BoxFut<'a, Result<CliReceipt, ObserveError>>;
}

#[derive(Default)]
pub(crate) struct ObserveRuntime {
    host: Option<Arc<dyn ObserveHost>>,
    bindings: Mutex<HashMap<WsConnectionId, ObservationBinding>>,
    source_locks: ContinuationLocks,
    destination_locks: ContinuationLocks,
}

type ContinuationLocks = Mutex<HashMap<String, Weak<AsyncMutex<()>>>>;

impl ObserveRuntime {
    fn host(&self) -> Result<&dyn ObserveHost, ObserveError> {
        self.host
            .as_deref()
            .ok_or_else(|| ObserveError::input("Session manager not available"))
    }

    fn binding(&self, connection: WsConnectionId) -> Option<ObservationBinding> {
        self.bindings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&connection)
            .cloned()
    }

    pub(crate) fn disconnect(&self, connection: WsConnectionId) {
        if let Some(host) = &self.host {
            host.unbind_connection(connection);
        }
        self.remove_binding(connection);
    }

    fn remove_binding(&self, connection: WsConnectionId) {
        self.bindings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&connection);
    }

    fn continuation_lock(locks: &ContinuationLocks, id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = locks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(id.into(), Arc::downgrade(&lock));
        lock
    }
}

fn field<'a>(frame: &'a Value, key: &str) -> Option<&'a str> {
    frame
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn authorize_selector(
    caller: &Caller,
    requested_project: Option<&str>,
    id: &str,
) -> Result<(), ObserveError> {
    let claimed_project = match caller {
        Caller::BrowserConfined(scope) => Some(scope.project_id.as_str()),
        Caller::Agent(scope) => Some(scope.project_id.as_str()),
        _ => None,
    };
    if !caller_permits(caller, requested_project.or(claimed_project), Some(id)) {
        return Err(ObserveError::refused());
    }
    Ok(())
}

async fn scoped_session(
    host: &dyn ObserveHost,
    caller: &Caller,
    id: &str,
    source: bool,
) -> Result<ObservedSession, ObserveError> {
    host.session(caller, id)
        .await?
        .filter(|row| caller_permits(caller, Some(&row.project_id), Some(id)))
        .ok_or_else(|| {
            let subject = if source { "Source session" } else { "Session" };
            ObserveError::not_found(format!("{subject} not found: {id}"))
        })
}

async fn send_frame(connection: &WsConnection, frame: Value) -> Result<(), WsHandlerError> {
    connection
        .sender
        .send(WsFrame::Text(frame.to_string()))
        .await
        .map_err(|_| WsHandlerError)
}

#[derive(Serialize)]
struct AttachReply<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    session_id: &'a str,
    external_id: Option<&'a str>,
    session_type: ObservedSessionType,
    #[serde(flatten)]
    metadata: &'a ObserveMetadata,
    messages: [Value; 0],
    total_count: usize,
}

enum ObserveReply {
    Single(Value),
    Continued {
        restored_mode: Option<Value>,
        confirmation: Value,
    },
}

impl ChatRuntime {
    pub fn with_observe_host(mut self, host: Arc<dyn ObserveHost>) -> Self {
        self.observation.host = Some(host);
        self
    }

    pub fn observed_session(&self, connection: WsConnectionId) -> Option<ObservationBinding> {
        self.observation.binding(connection)
    }

    pub(crate) async fn handle_observation(
        &self,
        connection: &WsConnection,
        kind: &str,
        frame: &Value,
    ) -> Option<Result<(), WsHandlerError>> {
        let result = match kind {
            "attach_to_session" => self
                .attach(connection, frame)
                .await
                .map(ObserveReply::Single),
            "detach_from_session" => self
                .detach(connection, frame)
                .await
                .map(ObserveReply::Single),
            "continue_in_chat" => self.continue_in_chat(&connection.caller, frame).await,
            "send_to_cli_session" => self
                .send_to_cli(connection, frame)
                .await
                .map(ObserveReply::Single),
            _ => return None,
        };
        Some(self.send_observation_reply(connection, result).await)
    }

    async fn send_observation_reply(
        &self,
        connection: &WsConnection,
        result: Result<ObserveReply, ObserveError>,
    ) -> Result<(), WsHandlerError> {
        match result {
            Ok(ObserveReply::Single(frame)) => send_frame(connection, frame).await,
            Ok(ObserveReply::Continued {
                restored_mode,
                confirmation,
            }) => {
                if let Some(mode) = restored_mode {
                    send_frame(connection, mode).await?;
                }
                send_frame(connection, confirmation).await
            }
            Err(error) => {
                send_frame(
                    connection,
                    json!({"type": "error", "code": error.code, "message": error.message}),
                )
                .await
            }
        }
    }

    async fn attach(
        &self,
        connection: &WsConnection,
        frame: &Value,
    ) -> Result<Value, ObserveError> {
        let id = field(frame, "session_id")
            .ok_or_else(|| ObserveError::input("attach_to_session requires session_id"))?;
        let caller = &connection.caller;
        authorize_selector(caller, field(frame, "project_id"), id)?;
        let host = self.observation.host()?;
        let session = scoped_session(host, caller, id, false).await?;
        if session.session_type != ObservedSessionType::Terminal {
            return Err(ObserveError::terminal_only("attach_to_session"));
        }
        let next = ObservationBinding {
            session_id: id.into(),
            project_id: session.project_id,
            external_id: session.external_id,
        };
        let reply = serde_json::to_value(AttachReply {
            kind: "attach_to_session_result",
            session_id: id,
            external_id: next.external_id.as_deref(),
            session_type: session.session_type,
            metadata: &session.metadata,
            messages: [],
            total_count: 0,
        })
        .map_err(|_| ObserveError::input("Failed to encode session metadata"))?;
        let previous = self.observed_session(connection.id);
        if previous.as_ref() != Some(&next) {
            host.bind(caller, connection.id, previous.as_ref(), Some(&next))
                .await?;
            self.observation
                .bindings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(connection.id, next);
        }
        Ok(reply)
    }

    async fn detach(
        &self,
        connection: &WsConnection,
        frame: &Value,
    ) -> Result<Value, ObserveError> {
        let id = field(frame, "session_id")
            .ok_or_else(|| ObserveError::input("detach_from_session requires session_id"))?;
        let caller = &connection.caller;
        authorize_selector(caller, field(frame, "project_id"), id)?;
        if let Some(previous) = self
            .observed_session(connection.id)
            .filter(|binding| binding.session_id == id)
        {
            if !caller_permits(caller, Some(&previous.project_id), Some(id)) {
                return Err(ObserveError::refused());
            }
            self.observation
                .host()?
                .bind(caller, connection.id, Some(&previous), None)
                .await?;
            self.observation.remove_binding(connection.id);
        }
        Ok(json!({"type": "detach_from_session_result", "session_id": id}))
    }

    async fn continue_in_chat(
        &self,
        caller: &Caller,
        frame: &Value,
    ) -> Result<ObserveReply, ObserveError> {
        let id = field(frame, "source_session_id")
            .ok_or_else(|| ObserveError::input("continue_in_chat requires source_session_id"))?;
        if frame
            .get("conversation_id")
            .is_some_and(|value| !value.is_null() && !value.is_string())
        {
            return Err(ObserveError::input(
                "continue_in_chat conversation_id must be a string",
            ));
        }
        let requested_project = field(frame, "project_id");
        authorize_selector(caller, requested_project, id)?;
        let host = self.observation.host()?;
        let lock = ObserveRuntime::continuation_lock(&self.observation.source_locks, id);
        let _guard = lock.lock().await;
        let source = scoped_session(host, caller, id, true).await?;
        let in_place = source.session_type == ObservedSessionType::Terminal;
        if in_place && !source.locally_owned {
            return Err(ObserveError::input(
                "Failed to release source session: source session is not owned by this machine",
            ));
        }
        let conversation_id = if in_place {
            id.to_owned()
        } else {
            field(frame, "conversation_id")
                .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned)
        };
        let lock = ObserveRuntime::continuation_lock(
            &self.observation.destination_locks,
            &conversation_id,
        );
        let _destination_guard = lock.lock().await;
        let existing_session_id = {
            let mut state = self.state();
            if state.conversations.iter().any(|(key, (live, _))| {
                key != &conversation_id
                    && live.session_id == id
                    && live.project_id == source.project_id
            }) {
                return Err(ObserveError {
                    code: "RESUME_BLOCKED",
                    message: "Cannot resume session: session is active in another web chat".into(),
                });
            }
            let crate::ws_heartbeat::ChatState {
                conversations,
                continuation_sources,
                ..
            } = &mut *state;
            continuation_sources.retain(|id, _| conversations.contains_key(id));
            match conversations.get(&conversation_id) {
                Some((live, _)) => {
                    if continuation_sources
                        .get(&conversation_id)
                        .is_some_and(|owner| owner != id)
                        || live.project_id != source.project_id
                        || !caller_permits(caller, Some(&live.project_id), Some(&live.session_id))
                        || (in_place && live.session_id != id)
                    {
                        return Err(ObserveError::refused());
                    }
                    Some(live.session_id.clone())
                }
                None => None,
            }
        };
        if let Some(reason) = host.resume_blocked(caller, id).await? {
            return Err(ObserveError {
                code: "RESUME_BLOCKED",
                message: format!("Cannot resume session: {reason}"),
            });
        }
        let request = ContinueRequest {
            source_session_id: id,
            conversation_id: &conversation_id,
            project_id: &source.project_id,
            existing_session_id: existing_session_id.as_deref().or(in_place.then_some(id)),
            provider: field(frame, "provider").or_else(|| {
                let source_provider = source.metadata.source.as_str();
                (!source_provider.is_empty()).then_some(source_provider)
            }),
            model: field(frame, "model").or(source.metadata.model.as_deref()),
            reasoning_effort: field(frame, "reasoning_effort"),
            chat_mode: field(frame, "chat_mode").or(source.metadata.chat_mode.as_deref()),
            fallback_context: FallbackContext::from_frame(frame),
        };
        if in_place {
            host.release_source(caller, id).await?;
        }
        let mut result = host.continue_session(caller, request).await?;
        if (in_place && result.session_id != id)
            || existing_session_id
                .as_ref()
                .is_some_and(|existing| *existing != result.session_id)
        {
            return Err(ObserveError::input(
                "Continued session did not retain its expected identity",
            ));
        }
        {
            let mut state = self.state();
            let (live, config) = state
                .conversations
                .entry(conversation_id.clone())
                .or_insert_with(|| {
                    (
                        LiveConversation {
                            session_id: result.session_id.clone(),
                            project_id: source.project_id.clone(),
                            last_activity: Utc::now(),
                        },
                        LiveConfig::default(),
                    )
                });
            if live.session_id != result.session_id || live.project_id != source.project_id {
                return Err(ObserveError::refused());
            }
            if let Some(mode) = result.mode {
                config.mode = mode;
            }
            config.provider.clone_from(&result.provider);
            state.web_conversations.insert(conversation_id.clone());
            state
                .continuation_sources
                .insert(conversation_id.clone(), id.into());
            state.clear_continuation_context(&conversation_id);
            if !result.resumed
                && let Some(context) = result.injected_context.take()
            {
                state.continuation_contexts.insert(
                    TurnIdentity {
                        conversation_id: conversation_id.clone(),
                        project_id: source.project_id.clone(),
                        session_id: result.session_id.clone(),
                    },
                    context,
                );
            }
        }
        let mode = result.mode.map(ChatMode::as_str);
        let restored_mode = mode.filter(|_| result.resumed).map(|mode| {
            json!({"type": "mode_changed", "conversation_id": conversation_id, "mode": mode, "reason": "session_restored"})
        });
        let confirmation = json!({
            "type": "session_continued",
            "conversation_id": conversation_id,
            "source_session_id": id,
            "db_session_id": result.session_id,
            "resumed": result.resumed,
            "ref": result.reference,
            "source": result.provider,
            "model": result.model,
            "chat_mode": mode,
            "reasoning_effort": result.reasoning_effort,
            "session_type": "web_chat",
            "status": "active",
            "resume_notice": result.resume_notice,
        });
        Ok(ObserveReply::Continued {
            restored_mode,
            confirmation,
        })
    }

    async fn send_to_cli(
        &self,
        connection: &WsConnection,
        frame: &Value,
    ) -> Result<Value, ObserveError> {
        if frame
            .get("content")
            .is_some_and(|content| !content.is_null() && !content.is_string())
        {
            return Err(ObserveError::input(
                "send_to_cli_session content must be a string",
            ));
        }
        let content = field(frame, "content").map(str::trim).unwrap_or_default();
        let attachments = frame
            .get("attachments")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let required = "send_to_cli_session requires session_id and content or attachments";
        let id = field(frame, "session_id").ok_or_else(|| ObserveError::input(required))?;
        if content.is_empty() && attachments.is_empty() {
            return Err(ObserveError::input(required));
        }
        let caller = &connection.caller;
        authorize_selector(caller, field(frame, "project_id"), id)?;
        let host = self.observation.host()?;
        let target = scoped_session(host, caller, id, false).await?;
        if target.session_type != ObservedSessionType::Terminal {
            return Err(ObserveError::terminal_only("send_to_cli_session"));
        }
        let origin = self.observed_session(connection.id);
        if let Some(binding) = &origin
            && binding.session_id != id
        {
            let origin = scoped_session(host, caller, &binding.session_id, false).await?;
            if origin.project_id != target.project_id {
                return Err(ObserveError::refused());
            }
        }
        let prepared;
        let content = if attachments.is_empty() {
            content
        } else {
            prepared = host
                .prepare_cli_attachments(caller, id, content, attachments)
                .await?;
            &prepared
        };
        let message = CliMessage {
            session_id: id,
            content,
            attached_origin: origin.as_ref().map(|binding| binding.session_id.as_str()),
            client_message_id: field(frame, "client_message_id"),
        };
        let result = host.send_cli(caller, message).await?;
        let (status, delivered, method) = match &result.delivery {
            CliDelivery::Queued => ("queued", false, "hook_piggyback"),
            CliDelivery::Delivered { method } => ("delivered", true, method.as_str()),
        };
        Ok(json!({
            "type": "send_to_cli_session_result",
            "session_id": id,
            "message_id": result.message_id,
            "client_message_id": message.client_message_id,
            "status": status,
            "delivered": delivered,
            "delivery_method": method,
        }))
    }
}

impl crate::ws_heartbeat::ChatState {
    pub(crate) fn clear_continuation_context(&mut self, conversation: &str) {
        self.continuation_contexts
            .retain(|identity, _| identity.conversation_id != conversation);
    }
}
