//! Dormant WebSocket configuration claims and their host effects.

use std::sync::{Arc, Weak};

use chrono::{DateTime, Utc};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{WsClaim, WsConnection, WsFrame, WsHandlerError, WsSchedule};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::ws_heartbeat::{ChatBinding, ChatRuntime, LiveConversation, caller_permits};
use crate::ws_turn::TurnIdentity;

pub(crate) const fn config_claim(message_type: &'static str) -> WsClaim {
    WsClaim {
        message_type,
        schedule: |_| WsSchedule::OnLoop,
    }
}

pub fn supported_provider(provider: &str) -> bool {
    crate::ws_turn::PROVIDERS.contains(&provider)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChatMode {
    Normal,
    #[default]
    Bypass,
    Plan,
}

impl ChatMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "normal" | "accept_edits" => Some(Self::Normal),
            "bypass" => Some(Self::Bypass),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Bypass => "bypass",
            Self::Plan => "plan",
        }
    }

    pub fn level(self) -> u8 {
        match self {
            Self::Plan => 0,
            Self::Normal => 1,
            Self::Bypass => 2,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveConfig {
    pub mode: ChatMode,
    pub provider: Option<String>,
    pub agent_name: Option<String>,
    pub workspace_generation: u64,
}

#[derive(Clone, Debug, Default)]
pub struct PendingChatConfig {
    pub mode: Option<String>,
    pub provider: Option<String>,
    pub agent_name: Option<String>,
    pub project_id: Option<String>,
    pub worktree_path: Option<String>,
    session_id: Option<String>,
    pub(crate) reset_plan_target: Option<TurnIdentity>,
    pub(crate) updated_at: Option<DateTime<Utc>>,
}

impl PartialEq for PendingChatConfig {
    fn eq(&self, other: &Self) -> bool {
        // Reapplying an identical choice refreshes expiry without invalidating preparation.
        self.mode == other.mode
            && self.provider == other.provider
            && self.agent_name == other.agent_name
            && self.project_id == other.project_id
            && self.worktree_path == other.worktree_path
            && self.session_id == other.session_id
            && self.reset_plan_target == other.reset_plan_target
    }
}

impl Eq for PendingChatConfig {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManagedTerminal {
    Native(String),
    OtherBackend,
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedConfig {
    pub project_id: String,
    pub provider: Option<String>,
    pub mode: Option<ChatMode>,
    /// Absent for a session of a nonterminal type.
    pub terminal: Option<ManagedTerminal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeSelector<'a> {
    Path(&'a str),
    Id(&'a str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigWorktree {
    pub path: String,
    pub branch: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleUpdate<'a> {
    Status,
    Project {
        project_id: &'a str,
        workspace_generation: u64,
    },
    Worktree {
        path: &'a str,
        workspace_generation: u64,
    },
    Provider(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigEffect<'a> {
    CancelTurn {
        conversation_id: &'a str,
    },
    PersistIdle {
        session_id: &'a str,
        update: IdleUpdate<'a>,
    },
    StopConversation {
        conversation_id: &'a str,
    },
    SyncLiveMode {
        conversation_id: &'a str,
        mode: ChatMode,
    },
    ReleasePlanAsRequestChanges {
        conversation_id: &'a str,
    },
    PersistModeVariables {
        session_id: &'a str,
        mode: ChatMode,
    },
    /// Update the stored mode and its session variables together.
    PersistAttachedMode {
        session_id: &'a str,
        mode: ChatMode,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonaDelivery {
    Delivered,
    Unconfirmed,
    Failed,
}

#[derive(Debug)]
pub struct ConfigError {
    pub code: &'static str,
    pub message: String,
}

impl ConfigError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new("ERROR", message)
    }

    fn denied() -> Self {
        Self::new(
            "FORBIDDEN",
            "Configuration target is outside the caller's scope",
        )
    }
}

/// Resolve selectors within the verified caller's scope and recheck ownership
/// when applying effects. Effects must be safe to retry after a partial failure.
pub trait ConfigHost: Send + Sync {
    /// Look up the session within the caller's scope. Foreign and absent rows
    /// both return None for confined callers.
    fn attached<'a>(
        &'a self,
        caller: &'a Caller,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<AttachedConfig>, ConfigError>>;

    fn worktree<'a>(
        &'a self,
        caller: &'a Caller,
        project_id: Option<&'a str>,
        selector: WorktreeSelector<'a>,
    ) -> BoxFut<'a, Result<ConfigWorktree, ConfigError>>;

    fn validate_agent<'a>(
        &'a self,
        caller: &'a Caller,
        project_id: Option<&'a str>,
        provider: Option<&'a str>,
        name: &'a str,
    ) -> BoxFut<'a, Result<(), ConfigError>>;

    fn apply<'a>(
        &'a self,
        caller: &'a Caller,
        effect: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>>;

    fn dispatch_persona<'a>(
        &'a self,
        caller: &'a Caller,
        session_id: &'a str,
        terminal_id: &'a str,
        name: &'a str,
    ) -> BoxFut<'a, PersonaDelivery>;
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) enum ConfigTarget {
    Conversation(String),
    AttachedSession(String),
}

#[derive(Clone, Copy)]
enum Switch<'a> {
    Agent(&'a str),
    Project(&'a str),
    Provider(&'a str),
    Worktree(WorktreeSelector<'a>),
}

enum Request<'a> {
    Mode(ChatMode),
    Switch(Switch<'a>),
}

/// Own the validated selector until the switch finishes, even if its frame is dropped.
enum IdleChange {
    Status,
    Project(String),
    Provider(String),
    Worktree(String),
}

fn field<'a>(frame: &'a Value, name: &str) -> Option<&'a str> {
    frame
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn parse_request<'a>(
    kind: &str,
    frame: &'a Value,
) -> Result<Option<(ConfigTarget, Request<'a>)>, ConfigError> {
    let conversation =
        field(frame, "conversation_id").map(|id| ConfigTarget::Conversation(id.into()));
    let attached =
        field(frame, "target_session_id").map(|id| ConfigTarget::AttachedSession(id.into()));
    let (target, request) = match kind {
        "set_agent" => {
            let name = field(frame, "agent_name").ok_or_else(|| {
                ConfigError::invalid(
                    "set_agent requires conversation_id or target_session_id and agent_name",
                )
            })?;
            if !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            {
                return Err(ConfigError::invalid(
                    "set_agent agent_name may only contain letters, numbers, '.', '_' and '-'",
                ));
            }
            let target = attached.or(conversation).ok_or_else(|| {
                ConfigError::invalid("set_agent requires a valid conversation_id and agent_name")
            })?;
            (Some(target), Request::Switch(Switch::Agent(name)))
        }
        "set_mode" => {
            let mode = match frame.get("mode") {
                None => ChatMode::Bypass,
                Some(value) => value.as_str().and_then(ChatMode::parse).ok_or_else(|| {
                    let display = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                    ConfigError::invalid(format!(
                        "Invalid mode: {display}. Must be one of {{'accept_edits', 'bypass', 'normal', 'plan'}}"
                    ))
                })?,
            };
            (attached.or(conversation), Request::Mode(mode))
        }
        "set_project" => {
            let message = "set_project requires conversation_id and project_id";
            let project =
                field(frame, "project_id").ok_or_else(|| ConfigError::invalid(message))?;
            let target = conversation.ok_or_else(|| ConfigError::invalid(message))?;
            (Some(target), Request::Switch(Switch::Project(project)))
        }
        "set_provider" => {
            let message = "set_provider requires conversation_id and provider";
            let provider = field(frame, "provider").ok_or_else(|| ConfigError::invalid(message))?;
            let target = conversation.ok_or_else(|| ConfigError::invalid(message))?;
            if !["agy", "claude", "codex", "droid", "grok"].contains(&provider) {
                return Err(ConfigError::invalid(format!(
                    "Invalid provider: {provider}. Must be one of ['agy', 'claude', 'codex', 'droid', 'grok']"
                )));
            }
            (Some(target), Request::Switch(Switch::Provider(provider)))
        }
        "set_worktree" => {
            let target = conversation
                .ok_or_else(|| ConfigError::invalid("set_worktree requires conversation_id"))?;
            let selector = field(frame, "worktree_path")
                .map(WorktreeSelector::Path)
                .or_else(|| field(frame, "worktree_id").map(WorktreeSelector::Id))
                .ok_or_else(|| {
                    ConfigError::invalid("set_worktree requires worktree_path or worktree_id")
                })?;
            (Some(target), Request::Switch(Switch::Worktree(selector)))
        }
        _ => return Ok(None),
    };
    Ok(target.map(|target| (target, request)))
}

impl ChatRuntime {
    pub fn with_config_host(host: Arc<dyn ConfigHost>) -> Self {
        let mut runtime = Self::default();
        runtime.config_host = Some(host);
        runtime
    }

    pub fn register_configured_conversation(
        &self,
        id: String,
        conversation: LiveConversation,
        config: LiveConfig,
    ) {
        let mut state = self.state();
        if !*state.intake_closed.borrow() {
            state.web_conversations.insert(id.clone());
            state
                .conversations
                .entry(id)
                .or_insert((conversation, config));
        }
    }

    pub fn pending_configuration(&self, conversation_id: &str) -> Option<PendingChatConfig> {
        self.state()
            .pending_configuration
            .get(conversation_id)
            .cloned()
    }

    pub fn live_configuration(&self, conversation_id: &str) -> Option<LiveConfig> {
        self.state()
            .conversations
            .get(conversation_id)
            .map(|(_, config)| config.clone())
    }

    fn config_host(&self) -> Result<&dyn ConfigHost, ConfigError> {
        self.config_host
            .as_deref()
            .ok_or_else(|| ConfigError::invalid("Session manager not available"))
    }

    pub(crate) fn configuration_lock(&self, target: &ConfigTarget) -> Arc<Mutex<()>> {
        let mut state = self.state();
        let locks = &mut state.configuration_locks;
        if let Some(lock) = locks.get(target).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(Mutex::new(()));
        locks.insert(target.clone(), Arc::downgrade(&lock));
        lock
    }

    pub(crate) async fn handle_configuration(
        &self,
        connection: &WsConnection,
        kind: &str,
        frame: &Value,
    ) -> Result<(), WsHandlerError> {
        let result = match parse_request(kind, frame) {
            Ok(Some((target, request))) => {
                let lock = self.configuration_lock(&target);
                let guard = lock.lock_owned().await;
                match target {
                    ConfigTarget::Conversation(id) => {
                        self.configure_conversation(connection, &id, request, guard)
                            .await
                    }
                    ConfigTarget::AttachedSession(id) => {
                        self.configure_attached(&connection.caller, &id, request)
                            .await
                    }
                }
            }
            Ok(None) => return Ok(()),
            Err(error) => Err(error),
        };
        let reply = match result {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(()),
            Err(error) => json!({"type": "error", "code": error.code, "message": error.message}),
        };
        connection
            .sender
            .send(WsFrame::Text(reply.to_string()))
            .await
            .map_err(|_| WsHandlerError)
    }

    async fn configure_conversation(
        &self,
        connection: &WsConnection,
        id: &str,
        request: Request<'_>,
        guard: OwnedMutexGuard<()>,
    ) -> Result<Option<Value>, ConfigError> {
        let (live, mut pending) = {
            let state = self.state();
            (
                state.conversations.get(id).cloned(),
                state
                    .pending_configuration
                    .get(id)
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let preparing = self.pending_turn_target(id);
        let caller = &connection.caller;
        let old_project = live.as_ref().map(|(live, _)| live.project_id.as_str());
        let reset_target = pending.reset_plan_target.as_ref();
        let project = reset_target
            .map(|target| target.project_id.as_str())
            .or(old_project)
            .or(preparing.as_ref().map(|turn| turn.project_id.as_str()))
            .or(pending.project_id.as_deref());
        let session = reset_target
            .map(|target| target.session_id.as_str())
            .or_else(|| live.as_ref().map(|(live, _)| live.session_id.as_str()))
            .or(preparing.as_ref().map(|turn| turn.session_id.as_str()))
            .or(pending.session_id.as_deref());
        if !caller_permits(caller, project, session) {
            return Err(ConfigError::denied());
        }

        let change = match request {
            Request::Mode(mode) => {
                if let Some((live, config)) = &live {
                    self.change_live_mode(caller, id, live, config, mode, preparing.is_some())
                        .await?;
                } else {
                    pending.mode = Some(mode.as_str().into());
                    pending.reset_plan_target = None;
                    pending.updated_at = Some(Utc::now());
                    self.state()
                        .pending_configuration
                        .insert(id.into(), pending);
                }
                self.bind_configuration(connection, id);
                return Ok(None);
            }
            Request::Switch(change) => change,
        };

        let generation = live.as_ref().map_or(0, |(_, config)| {
            config.workspace_generation.saturating_add(1)
        });
        let (update, reply) = match change {
            Switch::Agent(name) => {
                let old_name = live
                    .as_ref()
                    .and_then(|(_, config)| config.agent_name.as_deref());
                let provider = live
                    .as_ref()
                    .and_then(|(_, config)| config.provider.as_deref())
                    .or(pending.provider.as_deref());
                self.validate_agent(caller, project, provider, name).await?;
                if old_name == Some(name) {
                    return Ok(None);
                }
                pending.agent_name = Some(name.into());
                (
                    IdleChange::Status,
                    json!({"type": "agent_changed", "conversation_id": id, "agent_name": name}),
                )
            }
            Switch::Project(next) => {
                if !caller_permits(caller, Some(next), session)
                    || reset_target.is_some_and(|target| target.project_id != next)
                {
                    return Err(ConfigError::denied());
                }
                if old_project == Some(next) {
                    self.bind_configuration(connection, id);
                    return Ok(None);
                }
                pending.worktree_path = None;
                (
                    IdleChange::Project(next.into()),
                    json!({"type": "project_switched", "conversation_id": id, "old_project_id": old_project, "new_project_id": next}),
                )
            }
            Switch::Provider(provider) => {
                let old_provider = live
                    .as_ref()
                    .and_then(|(_, config)| config.provider.as_deref());
                if old_provider == Some(provider) {
                    return Ok(None);
                }
                pending.provider = Some(provider.into());
                (
                    IdleChange::Provider(provider.into()),
                    json!({"type": "provider_switched", "conversation_id": id, "old_provider": old_provider, "provider": provider}),
                )
            }
            Switch::Worktree(selector) => {
                let worktree = self
                    .config_host()?
                    .worktree(caller, project, selector)
                    .await?;
                pending.worktree_path = Some(worktree.path.clone());
                (
                    IdleChange::Worktree(worktree.path.clone()),
                    json!({"type": "worktree_switched", "conversation_id": id, "worktree_path": worktree.path, "new_branch": worktree.branch}),
                )
            }
        };

        let project_changed = matches!(change, Switch::Project(next) if project != Some(next));
        pending.session_id = if project_changed {
            None
        } else {
            session.map(str::to_owned)
        };
        pending.project_id = match change {
            Switch::Project(next) => Some(next.into()),
            _ => project.map(str::to_owned),
        };
        let rebind = matches!(update, IdleChange::Project(_));
        let runtime = self.teardown_handle();
        let caller = caller.clone();
        let conversation = id.to_owned();
        let task = tokio::spawn(async move {
            let id = conversation;
            let result = async {
                if let Some(target) = &preparing {
                    runtime
                        .interrupt_preparation(target)
                        .await
                        .map_err(ConfigError::invalid)?;
                }
                if let Some((live, _)) = &live {
                    let host = runtime.config_host()?;
                    host.apply(
                        &caller,
                        ConfigEffect::CancelTurn {
                            conversation_id: &id,
                        },
                    )
                    .await?;
                    runtime
                        .cancel_configured_turn(&id, live)
                        .await
                        .map_err(ConfigError::invalid)?;
                    host.apply(
                        &caller,
                        ConfigEffect::StopConversation {
                            conversation_id: &id,
                        },
                    )
                    .await?;
                    let update = match &update {
                        IdleChange::Status => IdleUpdate::Status,
                        IdleChange::Provider(provider) => IdleUpdate::Provider(provider),
                        IdleChange::Project(project_id) => IdleUpdate::Project {
                            project_id,
                            workspace_generation: generation,
                        },
                        IdleChange::Worktree(path) => IdleUpdate::Worktree {
                            path,
                            workspace_generation: generation,
                        },
                    };
                    host.apply(
                        &caller,
                        ConfigEffect::PersistIdle {
                            session_id: &live.session_id,
                            update,
                        },
                    )
                    .await?;
                }
                Ok::<_, ConfigError>(())
            }
            .await;
            if result.is_err() {
                tracing::warn!("Chat configuration switch failed");
            }
            result?;
            {
                let mut state = runtime.state();
                if live.is_some() {
                    state.conversations.remove(&id);
                    runtime.release_web_voice(&mut state, &id);
                    state.forget_voice_admissions_for(&id);
                    state.retirement_events.remove(&id);
                    state.provider_modes.remove(&id);
                    state.tool_contexts.remove(&id);
                    if state.unsettled_modes.remove(&id) {
                        pending.mode = Some(ChatMode::Plan.as_str().into());
                    }
                }
                if project_changed {
                    state.clear_continuation_context(&id);
                    state
                        .connections
                        .retain(|_, binding| binding.conversation_id != id);
                }
                pending.updated_at = Some(Utc::now());
                state.pending_configuration.insert(id.clone(), pending);
            }
            Ok::<_, ConfigError>(guard)
        });
        let _guard = task
            .await
            .map_err(|_| ConfigError::invalid("Chat configuration switch failed"))??;
        if rebind {
            self.bind_configuration(connection, id);
        }
        Ok(Some(reply))
    }

    fn bind_configuration(&self, connection: &WsConnection, id: &str) {
        let mut state = self.state();
        let (project_id, session_id) = match state.conversations.get(id) {
            Some((live, _)) => (Some(live.project_id.clone()), Some(live.session_id.clone())),
            None => (
                state
                    .pending_configuration
                    .get(id)
                    .and_then(|pending| pending.project_id.clone()),
                None,
            ),
        };
        state.forget_voice_admission(connection.id);
        state.connections.insert(
            connection.id,
            ChatBinding::for_connection(
                id.into(),
                project_id,
                session_id,
                &connection.caller,
                &connection.sender,
            ),
        );
    }

    async fn change_live_mode(
        &self,
        caller: &Caller,
        id: &str,
        live: &LiveConversation,
        config: &LiveConfig,
        mode: ChatMode,
        preparing: bool,
    ) -> Result<(), ConfigError> {
        if config.mode == mode && !self.state().unsettled_modes.contains(id) {
            self.state().provider_modes.remove(id);
            return Ok(());
        }
        // An error or cancellation can occur after the provider applies the change.
        // Keep reconciling requests, including requests for the old mode, until
        // provider permissions and stored variables have both been updated.
        self.state().unsettled_modes.insert(id.into());
        let host = self.config_host()?;
        if !preparing {
            host.apply(
                caller,
                ConfigEffect::SyncLiveMode {
                    conversation_id: id,
                    mode,
                },
            )
            .await?;
        }
        if mode != ChatMode::Plan {
            host.apply(
                caller,
                ConfigEffect::ReleasePlanAsRequestChanges {
                    conversation_id: id,
                },
            )
            .await?;
        }
        self.persist_turn_mode(caller, &live.session_id, mode)
            .await?;
        let mut state = self.state();
        if let Some((_, config)) = state.conversations.get_mut(id) {
            config.mode = mode;
        }
        state.provider_modes.remove(id);
        state.unsettled_modes.remove(id);
        Ok(())
    }

    pub(crate) async fn persist_turn_mode(
        &self,
        caller: &Caller,
        session_id: &str,
        mode: ChatMode,
    ) -> Result<(), ConfigError> {
        self.config_host()?
            .apply(
                caller,
                ConfigEffect::PersistModeVariables { session_id, mode },
            )
            .await
    }

    async fn validate_agent(
        &self,
        caller: &Caller,
        project: Option<&str>,
        provider: Option<&str>,
        name: &str,
    ) -> Result<(), ConfigError> {
        if name == "default" {
            return Ok(());
        }
        self.config_host()?
            .validate_agent(caller, project, provider, name)
            .await
    }

    async fn configure_attached(
        &self,
        caller: &Caller,
        id: &str,
        request: Request<'_>,
    ) -> Result<Option<Value>, ConfigError> {
        let claimed_project = match caller {
            Caller::BrowserConfined(scope) => Some(scope.project_id.as_str()),
            Caller::Agent(scope) => Some(scope.project_id.as_str()),
            _ => None,
        };
        if !caller_permits(caller, claimed_project, Some(id)) {
            return Err(ConfigError::denied());
        }
        let host = self.config_host()?;
        let attached = host
            .attached(caller, id)
            .await?
            .filter(|attached| caller_permits(caller, Some(&attached.project_id), Some(id)))
            .ok_or_else(|| ConfigError::new("NOT_FOUND", format!("Session not found: {id}")))?;
        match request {
            Request::Mode(mode) => {
                if attached.mode != Some(mode) {
                    host.apply(
                        caller,
                        ConfigEffect::PersistAttachedMode {
                            session_id: id,
                            mode,
                        },
                    )
                    .await?;
                }
                Ok(None)
            }
            Request::Switch(Switch::Agent(name)) => {
                let terminal = attached.terminal.ok_or_else(|| {
                    ConfigError::new(
                        "UNSUPPORTED_SESSION_TYPE",
                        "set_agent target_session_id only supports terminal sessions",
                    )
                })?;
                self.validate_agent(
                    caller,
                    Some(&attached.project_id),
                    attached.provider.as_deref(),
                    name,
                )
                .await?;
                let terminal_id = match terminal {
                    ManagedTerminal::Native(id) => id,
                    ManagedTerminal::OtherBackend => {
                        return Err(ConfigError::new(
                            "UNSUPPORTED_TERMINAL_BACKEND",
                            "Persona switching requires a native terminal",
                        ));
                    }
                    ManagedTerminal::Missing => {
                        return Err(ConfigError::new(
                            "NO_TERMINAL_TARGET",
                            format!("Session {id} has no managed terminal for persona switching"),
                        ));
                    }
                };
                match host.dispatch_persona(caller, id, &terminal_id, name).await {
                    PersonaDelivery::Delivered => Ok(Some(
                        json!({"type": "agent_changed", "target_session_id": id, "agent_name": name}),
                    )),
                    PersonaDelivery::Unconfirmed => Err(ConfigError::new(
                        "PERSONA_DISPATCH_UNCONFIRMED",
                        "Persona command delivery is unconfirmed",
                    )),
                    PersonaDelivery::Failed => Err(ConfigError::new(
                        "PERSONA_DISPATCH_FAILED",
                        "Failed to send persona command to attached session",
                    )),
                }
            }
            _ => Ok(None),
        }
    }
}
