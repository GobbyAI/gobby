//! Dormant chat turns for an admitted in-process caller without a WebSocket, such as
//! the communications backend. The caller supplies the frame sink.

use std::sync::Arc;

use chrono::Utc;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{WsHandlerError, WsSender};

use crate::ws_config::{ChatMode, ConfigTarget};
use crate::ws_heartbeat::{ChatRuntime, caller_permits};
use crate::ws_retirement::INTAKE_CLOSED;
use crate::ws_turn::{
    PROVIDERS, TurnDelivery, TurnEnd, TurnHost, TurnIdentity, TurnRequest, error,
};

const UNAVAILABLE: &str = "Chat target is unavailable";

/// One chat turn from a caller that is not a WebSocket connection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallerTurn {
    pub conversation_id: String,
    pub request_id: String,
    pub content: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub project_id: Option<String>,
}

/// How a caller turn ended. `Finished` covers a done frame and an error frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallerTurnEnd {
    Finished,
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallerReset {
    NoLiveChat,
    Reset,
    ResetWithUnsavedPlan,
}

impl ChatRuntime {
    /// Runs one turn and waits for it; the sink receives the web chat frames.
    /// The turn is stopped and superseded like a web turn. Dropping the
    /// returned future stops it. Caller turns never speak.
    pub async fn run_caller_turn(
        &self,
        caller: &Caller,
        turn: CallerTurn,
        sink: Arc<dyn WsSender>,
    ) -> Result<CallerTurnEnd, WsHandlerError> {
        let refuse = async |message: &str| {
            error(sink.as_ref(), &turn.request_id, message)
                .await
                .map(|()| CallerTurnEnd::Finished)
        };
        if self.intake_is_closed() {
            return refuse(INTAKE_CLOSED).await;
        }
        let Some(host) = self.turn_host.clone() else {
            return refuse(UNAVAILABLE).await;
        };
        if let Some(provider) = turn.provider.as_deref()
            && !PROVIDERS.contains(&provider)
        {
            return refuse(&format!("Invalid provider '{provider}'")).await;
        }
        if turn.content.trim().is_empty() {
            return refuse("Invalid chat content").await;
        }
        let id = turn.conversation_id.clone();
        let lock = self.configuration_lock(&ConfigTarget::Conversation(id.clone()));
        let guard = lock.clone().lock_owned().await;
        let target = match self.live_target(&id) {
            Some(target) => Some(target),
            None => match host.resolve(&id, None).await {
                Ok(target) => target,
                Err(_) => return refuse(UNAVAILABLE).await,
            },
        };
        let Some(target) = target.filter(|target| {
            target.conversation_id == id
                && turn
                    .project_id
                    .as_deref()
                    .is_none_or(|project| project == target.project_id)
                && caller_permits(caller, Some(&target.project_id), Some(&target.session_id))
                && self.active_target_matches(target)
        }) else {
            return refuse(UNAVAILABLE).await;
        };
        if !self.pending_target_matches(&id, Some(&target)) {
            return refuse(UNAVAILABLE).await;
        }
        let request = TurnRequest {
            target,
            request_id: turn.request_id.clone(),
            message_id: None,
            provider: turn.provider.clone(),
            model: turn.model.clone(),
            content: turn.content.clone(),
            content_blocks: Vec::new(),
            pending: self.pending_configuration(&id),
            live_config: self.live_configuration(&id),
            injected_context: None,
        };
        let (_, finished) = self
            .admit_preparation(
                &host,
                request,
                TurnDelivery::new(sink, None),
                caller,
                None,
                lock,
            )
            .await;
        drop(guard);
        // Dropping `finished` with this future makes the turn's own task stop it.
        match finished.await {
            Ok(result) => result.map(|()| CallerTurnEnd::Finished),
            Err(_) => Ok(CallerTurnEnd::Interrupted),
        }
    }

    /// Ends the conversation's live session; false when it has none. A running
    /// turn is stopped first.
    pub async fn reset_caller_conversation(
        &self,
        caller: &Caller,
        conversation_id: &str,
    ) -> Result<bool, String> {
        self.reset_caller_conversation_with_outcome(caller, conversation_id)
            .await
            .map(|outcome| outcome != CallerReset::NoLiveChat)
    }

    /// Returns whether reset left an unsaved Plan restriction for the caller's successor.
    pub async fn reset_caller_conversation_with_outcome(
        &self,
        caller: &Caller,
        conversation_id: &str,
    ) -> Result<CallerReset, String> {
        let host = self.turn_host.clone().ok_or(UNAVAILABLE)?;
        let lock = self.configuration_lock(&ConfigTarget::Conversation(conversation_id.into()));
        let _guard = lock.lock().await;
        let Some(target) = self.live_target(conversation_id) else {
            return Ok(CallerReset::NoLiveChat);
        };
        if !caller_permits(caller, Some(&target.project_id), Some(&target.session_id)) {
            return Err(UNAVAILABLE.into());
        }
        let unsaved_plan = self
            .end_live_session(host.as_ref(), conversation_id, &target)
            .await?;
        Ok(if unsaved_plan {
            CallerReset::ResetWithUnsavedPlan
        } else {
            CallerReset::Reset
        })
    }

    /// Applies mode, agent and project before the conversation's next turn. A
    /// live session with different context is reset, stopping its turn.
    pub async fn configure_caller_conversation(
        &self,
        caller: &Caller,
        conversation_id: &str,
        mode: &str,
        agent_name: &str,
        project_id: &str,
    ) -> Result<(), String> {
        let mode = ChatMode::parse(mode).ok_or_else(|| format!("Unsupported chat mode: {mode}"))?;
        let host = self.turn_host.clone().ok_or(UNAVAILABLE)?;
        let lock = self.configuration_lock(&ConfigTarget::Conversation(conversation_id.into()));
        let _guard = lock.lock().await;
        let live = self.live_target(conversation_id);
        let resolved = match live.clone() {
            Some(target) => Some(target),
            None => host
                .resolve(conversation_id, None)
                .await
                .map_err(|_| UNAVAILABLE.to_owned())?,
        };
        let session = resolved.as_ref().map(|target| target.session_id.as_str());
        if !caller_permits(caller, Some(project_id), session)
            || live.as_ref().is_some_and(|target| {
                !caller_permits(caller, Some(&target.project_id), Some(&target.session_id))
            })
            || self
                .pending_configuration(conversation_id)
                .is_some_and(|pending| {
                    pending.reset_plan_target.as_ref().is_some_and(|target| {
                        Some(target) != resolved.as_ref()
                            || !caller_permits(
                                caller,
                                Some(&target.project_id),
                                Some(&target.session_id),
                            )
                    })
                })
        {
            return Err(UNAVAILABLE.into());
        }
        if let Some(target) = live {
            let config = self.live_configuration(conversation_id).unwrap_or_default();
            if config.agent_name.as_deref().unwrap_or("default") == agent_name
                && target.project_id == project_id
                && config.mode == mode
            {
                return Ok(());
            }
            self.end_live_session(host.as_ref(), conversation_id, &target)
                .await?;
        }
        let mut state = self.state();
        let pending = state
            .pending_configuration
            .entry(conversation_id.to_owned())
            .or_default();
        pending.mode = Some(mode.as_str().into());
        pending.reset_plan_target = None;
        pending.agent_name = Some(agent_name.into());
        pending.project_id = Some(project_id.into());
        pending.updated_at = Some(Utc::now());
        Ok(())
    }

    /// Resolves the provider and model serving the conversation: its live
    /// session first when the caller is admitted to it, then the request, then
    /// the configured default binding.
    pub fn resolve_caller_binding(
        &self,
        caller: &Caller,
        conversation_id: &str,
        provider: Option<&str>,
        model: Option<&str>,
        configured: Option<(&str, Option<&str>)>,
    ) -> (String, Option<String>) {
        let configured =
            configured.and_then(|(provider, model)| Some((known_provider(provider)?, model)));
        let live = self.live_target(conversation_id).filter(|target| {
            caller_permits(caller, Some(&target.project_id), Some(&target.session_id))
        });
        if let Some((target, config)) = live.zip(self.live_configuration(conversation_id)) {
            let live_provider = config.provider.as_deref().and_then(known_provider);
            let live_model = self
                .turn_host
                .as_ref()
                .and_then(|host| host.live_model(&target))
                .filter(|model| !model.is_empty())
                .or_else(|| {
                    configured
                        .filter(|(provider, _)| Some(*provider) == live_provider)
                        .and_then(|(_, model)| model.map(str::to_owned))
                });
            return (live_provider.unwrap_or("claude").into(), live_model);
        }
        let mut effective_provider = provider.and_then(known_provider);
        let mut effective_model = model
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        if effective_provider.is_none()
            && let Some((provider, model)) = configured
        {
            effective_provider = Some(provider);
            effective_model = effective_model.or_else(|| model.map(str::to_owned));
        }
        (
            effective_provider.unwrap_or("claude").into(),
            effective_model,
        )
    }

    pub(crate) async fn end_live_session(
        &self,
        host: &dyn TurnHost,
        conversation_id: &str,
        target: &TurnIdentity,
    ) -> Result<bool, String> {
        // A caller reset stops the runtime without SessionEnd, as Python's
        // reset_chat_session does (_streaming.py:442-448); SessionEnd belongs to clear, delete
        // and idle cleanup (session_lifecycle.py:134, :180, :241).
        self.interrupt(target).await?;
        self.finish_live_session(host, conversation_id, target, None)
            .await
    }

    pub(crate) async fn finish_live_session(
        &self,
        host: &dyn TurnHost,
        conversation_id: &str,
        target: &TurnIdentity,
        serving_deadline: Option<tokio::time::Instant>,
    ) -> Result<bool, String> {
        if let Some(deadline) = serving_deadline {
            host.end_serving(target, deadline).await?;
        } else {
            host.end(target, TurnEnd::Reset).await?;
        }
        let mut state = self.state();
        state.conversations.remove(conversation_id);
        self.release_web_voice(&mut state, conversation_id);
        state.retirement_events.remove(conversation_id);
        let unsaved_plan = state.unsettled_modes.remove(conversation_id);
        if unsaved_plan {
            let pending = state
                .pending_configuration
                .entry(conversation_id.to_owned())
                .or_default();
            pending.mode = Some(ChatMode::Plan.as_str().into());
            pending.reset_plan_target = Some(target.clone());
            pending.updated_at = Some(Utc::now());
        }
        state.provider_modes.remove(conversation_id);
        state.tool_contexts.remove(conversation_id);
        state.revoke_turn_delivery(conversation_id);
        Ok(unsaved_plan)
    }
}

fn known_provider(value: &str) -> Option<&'static str> {
    let value = value.trim().to_ascii_lowercase();
    PROVIDERS.into_iter().find(|provider| *provider == value)
}
