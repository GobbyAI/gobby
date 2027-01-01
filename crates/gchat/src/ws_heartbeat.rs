//! Shared WebSocket chat runtime state and its heartbeat claim.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use chrono::{DateTime, Utc};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsConnectionId, WsDisconnectReason, WsHandlerError,
    WsLifecyclePort, WsSchedule, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

use crate::turn_hooks::ContextQueue;
use crate::ws_config::{
    ChatMode, ConfigHost, ConfigTarget, LiveConfig, PendingChatConfig, config_claim,
};
use crate::ws_decisions::{DecisionHost, decision_claim};
use crate::ws_observe::{ObserveRuntime, observe_claim};
use crate::ws_turn::wake::WebChatWakeAdmission;
use crate::ws_turn::{ActiveTurn, TurnHost, TurnIdentity, turn_claim};

const HEARTBEAT: &str = "heartbeat";
const CLAIMS: &[WsClaim] = &[
    WsClaim {
        message_type: HEARTBEAT,
        schedule: |_| WsSchedule::OnLoop,
    },
    config_claim("set_agent"),
    config_claim("set_mode"),
    config_claim("set_project"),
    config_claim("set_provider"),
    config_claim("set_worktree"),
    observe_claim("attach_to_session"),
    observe_claim("detach_from_session"),
    observe_claim("continue_in_chat"),
    observe_claim("send_to_cli_session"),
    decision_claim("ask_user_response"),
    decision_claim("tool_approval_response"),
    decision_claim("plan_approval_response"),
    turn_claim("chat_message"),
    turn_claim("stop_chat"),
    turn_claim("clear_chat"),
    turn_claim("delete_chat"),
];

/// The stored identity and activity of an open web chat conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveConversation {
    pub project_id: String,
    pub session_id: String,
    pub last_activity: DateTime<Utc>,
}

#[derive(Default)]
pub(crate) struct ChatState {
    pub(crate) intake_closed: tokio::sync::watch::Sender<bool>,
    pub(crate) conversations: HashMap<String, (LiveConversation, LiveConfig)>,
    pub(crate) web_conversations: HashSet<String>,
    pub(crate) retirement_events: HashMap<String, TurnIdentity>,
    pub(crate) continuation_sources: HashMap<String, String>,
    pub(crate) continuation_contexts: HashMap<TurnIdentity, String>,
    pub(crate) pending_configuration: HashMap<String, PendingChatConfig>,
    pub(crate) connections: HashMap<WsConnectionId, ChatBinding>,
    pub(crate) voice_admissions: HashMap<WsConnectionId, Weak<TurnIdentity>>,
    /// Who each connected client is, bound to a conversation or not.
    callers: HashMap<WsConnectionId, Caller>,
    pub(crate) configuration_locks: HashMap<ConfigTarget, Weak<tokio::sync::Mutex<()>>>,
    pub(crate) unsettled_modes: HashSet<String>,
    pub(crate) provider_modes: HashMap<String, ChatMode>,
    pub(crate) active_turns: HashMap<String, ActiveTurn>,
    pub(crate) pending_turns: HashMap<String, crate::ws_turn::PendingTurn>,
    /// Each entry has a worker. The admission is that of the newest queued wake, if one waits.
    pub(crate) web_chat_wakes: HashMap<TurnIdentity, Option<WebChatWakeAdmission>>,
    /// The tool context a live conversation owes its next prompt, for one whole identity.
    pub(crate) tool_contexts: HashMap<String, (TurnIdentity, ContextQueue)>,
}

impl ChatState {
    pub(crate) fn wake_target_is_current(&self, target: &TurnIdentity) -> bool {
        !*self.intake_closed.borrow()
            && self
                .conversations
                .get(&target.conversation_id)
                .is_some_and(|(live, _)| {
                    live.project_id == target.project_id && live.session_id == target.session_id
                })
    }

    pub(crate) fn conversation_for_session(&self, session: Uuid) -> Option<TurnIdentity> {
        let mut matches = self
            .conversations
            .iter()
            .filter(|(_, (live, _))| Uuid::parse_str(&live.session_id).ok() == Some(session));
        let (conversation_id, (live, _)) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(TurnIdentity {
            conversation_id: conversation_id.clone(),
            project_id: live.project_id.clone(),
            session_id: live.session_id.clone(),
        })
    }

    pub(crate) fn voice_connection_is_open(&self, connection: &WsConnection) -> bool {
        self.callers.get(&connection.id) == Some(&connection.caller)
    }

    pub(crate) fn revoke_turn_delivery(&mut self, conversation_id: &str) {
        self.forget_voice_admissions_for(conversation_id);
        for binding in self.connections.values_mut() {
            if binding.conversation_id == conversation_id {
                // Keep the socket bound while its next heartbeat reauthorizes turn output.
                binding.delivery = None;
            }
        }
    }

    pub(crate) fn effective_mode(&self, conversation: &str, ceiling: ChatMode) -> ChatMode {
        self.provider_modes
            .get(conversation)
            .copied()
            .filter(|mode| mode.level() < ceiling.level())
            .unwrap_or(ceiling)
    }
}

pub(crate) struct ChatBinding {
    pub(crate) conversation_id: String,
    pub(crate) project_id: Option<String>,
    pub(crate) delivery: Option<ChatDelivery>,
    pub(crate) voice_prefill: bool,
}

pub(crate) struct ChatDelivery {
    pub(crate) session_id: String,
    pub(crate) caller: Caller,
    pub(crate) sender: Arc<dyn WsSender>,
}

impl ChatBinding {
    pub(crate) fn for_connection(
        conversation_id: String,
        project_id: Option<String>,
        session_id: Option<String>,
        caller: &Caller,
        sender: &Arc<dyn WsSender>,
    ) -> Self {
        Self {
            conversation_id,
            project_id,
            delivery: session_id.map(|session_id| ChatDelivery {
                session_id,
                caller: caller.clone(),
                sender: sender.clone(),
            }),
            voice_prefill: false,
        }
    }
}

/// Single owner of live conversations and per-connection chat bindings.
#[derive(Default)]
pub struct ChatRuntime {
    state: Arc<Mutex<ChatState>>,
    pub(crate) config_host: Option<Arc<dyn ConfigHost>>,
    pub(crate) decision_host: Option<Arc<dyn DecisionHost>>,
    pub(crate) reconnect_host: Option<Arc<dyn crate::ws_reconnect::ReconnectHost>>,
    pub(crate) turn_host: Option<Arc<dyn TurnHost>>,
    pub(crate) turn_store: Option<crate::turn_storage::TurnStore>,
    pub(crate) speech: Option<Arc<dyn crate::speech::ChatSpeech>>,
    /// The hook pipeline's lifecycle port, evaluated at each web-chat lifecycle moment.
    pub(crate) lifecycle: Option<Arc<dyn crate::lifecycle::LifecyclePort>>,
    pub(crate) observation: ObserveRuntime,
}

impl ChatRuntime {
    pub(crate) fn state(&self) -> MutexGuard<'_, ChatState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state itself, for a turn that reads the live mode while it runs.
    pub(crate) fn shared_state(&self) -> Arc<Mutex<ChatState>> {
        Arc::clone(&self.state)
    }

    /// The shared state and ports needed by owned cleanup. Observation, decision,
    /// reconnect and turn hosts are absent. The caller passes any turn host separately.
    pub(crate) fn teardown_handle(&self) -> Self {
        Self {
            state: self.shared_state(),
            lifecycle: self.lifecycle.clone(),
            config_host: self.config_host.clone(),
            speech: self.speech.clone(),
            ..Self::default()
        }
    }

    /// A provider load must not keep the state that owns its cancellation alive.
    pub(crate) fn preparation_handle(&self) -> impl Fn() -> Option<Self> + use<> {
        let state = Arc::downgrade(&self.state);
        let lifecycle = self.lifecycle.clone();
        let config_host = self.config_host.clone();
        let speech = self.speech.clone();
        let turn_store = self.turn_store.clone();
        move || {
            Some(Self {
                state: state.upgrade()?,
                lifecycle: lifecycle.clone(),
                config_host: config_host.clone(),
                speech: speech.clone(),
                turn_store: turn_store.clone(),
                decision_host: None,
                reconnect_host: None,
                turn_host: None,
                observation: ObserveRuntime::default(),
            })
        }
    }

    /// Store a newly opened conversation without replacing an existing binding.
    pub fn register_conversation(&self, id: String, conversation: LiveConversation) {
        self.register_configured_conversation(id, conversation, LiveConfig::default());
    }

    /// Resolve the live conversation that owns a durable session's pending wake.
    pub fn wake_target(&self, session: Uuid) -> Option<TurnIdentity> {
        let state = self.state();
        if *state.intake_closed.borrow() {
            return None;
        }
        state.conversation_for_session(session)
    }

    pub fn conversation(&self, id: &str) -> Option<LiveConversation> {
        self.state()
            .conversations
            .get(id)
            .map(|(live, _)| live.clone())
    }

    /// Web chats own the interactive voice lifetime; caller turns do not.
    pub fn web_chat_idle(&self) -> bool {
        self.state().web_conversations.is_empty()
    }

    /// Return the associated conversation and its known project.
    pub fn connection_conversation(&self, connection: WsConnectionId) -> Option<(String, String)> {
        let state = self.state();
        let binding = state.connections.get(&connection)?;
        Some((binding.conversation_id.clone(), binding.project_id.clone()?))
    }

    /// The conversation the connection is bound to, whatever its project: an empty
    /// conversation is `Some("")`. A confined browser starts bound to the session of its
    /// credential, as in Python. `None` when the connection has neither.
    pub fn connection_conversation_id(&self, connection: WsConnectionId) -> Option<String> {
        let state = self.state();
        if let Some(binding) = state.connections.get(&connection) {
            return Some(binding.conversation_id.clone());
        }
        match state.callers.get(&connection)? {
            Caller::BrowserConfined(scope) => scope.session_id.clone(),
            _ => None,
        }
    }

    /// Whether the connection's caller is known, from its connect hook to its disconnect hook.
    pub fn connection_known(&self, connection: WsConnectionId) -> bool {
        self.state().callers.contains_key(&connection)
    }

    /// Check the currently admitted socket caller against an already resolved scope.
    pub fn connection_permits(
        &self,
        connection: WsConnectionId,
        project: &str,
        session: &str,
    ) -> bool {
        self.state()
            .callers
            .get(&connection)
            .is_some_and(|caller| caller_permits(caller, Some(project), Some(session)))
    }

    fn refresh_activity(&self, connection: &WsConnection, id: &str) {
        let mut state = self.state();
        let stale_voice_admission = state.voice_admissions.contains_key(&connection.id)
            && state.voice_chat_target(connection, Some(id)).is_none();
        let Some((conversation, _)) = state.conversations.get_mut(id) else {
            return;
        };
        if !caller_permits(
            &connection.caller,
            Some(&conversation.project_id),
            Some(&conversation.session_id),
        ) {
            return;
        }
        conversation.last_activity = Utc::now();
        let binding = ChatBinding::for_connection(
            id.to_owned(),
            Some(conversation.project_id.clone()),
            Some(conversation.session_id.clone()),
            &connection.caller,
            &connection.sender,
        );
        if stale_voice_admission {
            state.forget_voice_admission(connection.id);
        }
        state.connections.insert(connection.id, binding);
    }
}

impl WsClaimPort for ChatRuntime {
    fn claims(&self) -> &'static [WsClaim] {
        CLAIMS
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        message_type: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if message_type == HEARTBEAT {
                if let Some(id) = frame.get("conversation_id").and_then(Value::as_str) {
                    self.refresh_activity(connection, id);
                }
                Ok(())
            } else if let Some(result) = self
                .handle_observation(connection, message_type, &frame)
                .await
            {
                result
            } else if let Some(result) =
                self.handle_decision(connection, message_type, &frame).await
            {
                result
            } else if let Some(result) = self.handle_turn(connection, message_type, &frame).await {
                result
            } else {
                self.handle_configuration(connection, message_type, &frame)
                    .await
            }
        })
    }
}

/// Whether `caller` may act on `session` in `project`.
pub fn caller_permits(caller: &Caller, project: Option<&str>, session: Option<&str>) -> bool {
    match caller {
        Caller::BrowserConfined(scope) => {
            project == Some(scope.project_id.as_str())
                && scope
                    .session_id
                    .as_deref()
                    .is_none_or(|id| session == Some(id))
        }
        Caller::Agent(scope) => {
            project == Some(scope.project_id.as_str()) && session == Some(scope.session_id.as_str())
        }
        Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass => true,
        _ => false,
    }
}

impl WsLifecyclePort for ChatRuntime {
    fn connected<'a>(
        &'a self,
        connection: &'a WsConnection,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.state()
                .callers
                .insert(connection.id, connection.caller.clone());
            self.rebroadcast_pending(connection).await
        })
    }

    fn disconnected<'a>(
        &'a self,
        connection: &'a WsConnection,
        _reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            {
                let mut state = self.state();
                state.connections.remove(&connection.id);
                state.forget_voice_admission(connection.id);
                state.callers.remove(&connection.id);
            }
            self.disconnect_turns(connection.id).await;
            self.observation.disconnect(connection.id);
            Ok(())
        })
    }
}

#[cfg(test)]
#[path = "ws_heartbeat/tests.rs"]
mod tests;
