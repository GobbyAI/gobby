//! Each installed turn owns its provider callback authority.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::chat_rows::lock_turn_row;
use gobby_sessions::model::SessionRow;
use serde_json::Value;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use uuid::Uuid;

use super::interactions::{PERSIST_LIMIT, Pending, PlanState};
use super::ports::{HostPorts, StoredChat};
use super::{ProviderHost, Registry};
use crate::lifecycle::LifecycleError;
use crate::store::{NewMessage, save_in};
use crate::turn_hooks::{ToolRefusal, TurnHooks};
use crate::ws_config::ChatMode;
use crate::ws_turn::{TurnIdentity, TurnSession};

pub(super) const INTERRUPT_LIMIT: Duration = Duration::from_secs(5);
pub(super) const STOP_LIMIT: Duration = Duration::from_secs(10);

pub(super) struct Session {
    pub provider: Arc<dyn ProviderHost>,
    pub target: TurnIdentity,
    pub ports: Arc<dyn HostPorts>,
    registry: Weak<Registry>,
    state: Mutex<State>,
    writes_finished: Notify,
}

pub(super) struct State {
    pub started: Option<TurnSession>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub root: Option<PathBuf>,
    pub approved: Vec<String>,
    pub cleared_external_id: Option<String>,
    pub must_stop: bool,
    pub preparation_stop_failed: bool,
    // Keep the chat state while its provider is stopped or awaiting cleanup.
    pub relaunch_pending: bool,
    pub ending: bool,
    pub plan: PlanState,
    pub pending: HashMap<String, Pending>,
    pub writes: usize,
    active: Option<ActiveTurn>,
    interrupt: Option<watch::Receiver<Option<bool>>>,
}

struct ActiveTurn {
    token: Arc<()>,
    request_id: String,
    hooks: TurnHooks,
    feedback: Option<Arc<str>>,
}

impl State {
    pub fn host_ready(&self) -> bool {
        self.started.is_some() && !self.must_stop && !self.ending && !self.relaunch_pending
    }

    fn clear_active_turn(&mut self) -> bool {
        self.pending.clear();
        let Some(active) = self.active.take() else {
            return false;
        };
        active.hooks.with_notifications(|state, notifications| {
            notifications.close_pending_without_call(state);
        });
        true
    }

    pub fn is_live(&self, token: &Arc<()>) -> bool {
        !self.ending
            && !self.must_stop
            && self
                .active
                .as_ref()
                .is_some_and(|turn| Arc::ptr_eq(&turn.token, token))
    }

    pub fn matches_callback(&self, token: &Arc<()>, request_id: &str) -> bool {
        self.is_live(token)
            && self
                .active
                .as_ref()
                .is_some_and(|turn| turn.request_id == request_id)
    }

    pub fn current_hooks(&self, token: &Arc<()>) -> Option<&TurnHooks> {
        self.active
            .as_ref()
            .filter(|_| self.is_live(token))
            .map(|turn| &turn.hooks)
    }

    fn callback_hooks(&self, token: &Arc<()>, request_id: &str) -> Result<&TurnHooks, ToolRefusal> {
        if !self.matches_callback(token, request_id) {
            return Err(ToolRefusal::Stopped);
        }
        self.current_hooks(token).ok_or(ToolRefusal::Stopped)
    }

    pub fn active_token(&self) -> Option<Arc<()>> {
        self.active.as_ref().map(|turn| turn.token.clone())
    }
}

impl Session {
    pub(super) fn begin_storage(self: &Arc<Self>, registry: &Registry) -> Option<StorageOwner> {
        let state = self.state();
        if state.ending || state.must_stop {
            return None;
        }
        let provider = state.started.as_ref()?.config.provider.as_ref()?.clone();
        let session_id = self.target.session_id.parse().ok()?;
        let project_id = self.target.project_id.parse().ok()?;
        let generation = Arc::new(());
        registry
            .storage_generations()
            .insert(self.target.clone(), generation.clone());
        Some(StorageOwner {
            session: self.clone(),
            generation,
            provider,
            session_id,
            project_id,
        })
    }

    pub fn new(
        provider: Arc<dyn ProviderHost>,
        ports: Arc<dyn HostPorts>,
        row: StoredChat,
        registry: Weak<Registry>,
    ) -> Self {
        Self {
            provider,
            ports,
            registry,
            target: row.target,
            state: Mutex::new(State {
                started: None,
                model: row.model,
                reasoning_effort: None,
                root: row.project_root,
                approved: if row.cleared_external_id.is_some() {
                    Vec::new()
                } else {
                    row.approved_tools
                },
                cleared_external_id: row.cleared_external_id,
                must_stop: false,
                preparation_stop_failed: false,
                relaunch_pending: false,
                ending: false,
                plan: PlanState::default(),
                pending: HashMap::new(),
                writes: 0,
                active: None,
                interrupt: None,
            }),
            writes_finished: Notify::new(),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn needs_relaunch(&self) -> bool {
        let (ending, pending) = {
            let state = self.state();
            (state.ending, state.relaunch_pending)
        };
        !ending && (pending || self.provider.needs_new_launch(&self.target))
    }

    pub fn callbacks(self: &Arc<Self>) -> Option<Callbacks> {
        let state = self.state();
        let token = state.active_token()?;
        state.is_live(&token).then(|| Callbacks {
            session: Arc::downgrade(self),
            token,
        })
    }

    pub fn install<'a>(
        self: &'a Arc<Self>,
        request_id: &str,
        hooks: TurnHooks,
    ) -> Result<(TurnGuard<'a>, Option<String>, Callbacks), ToolRefusal> {
        let mut state = self.state();
        if state.active.is_some() || !state.host_ready() {
            return Err(ToolRefusal::Stopped);
        }
        let stored_mode = state
            .started
            .as_ref()
            .ok_or(ToolRefusal::Stopped)?
            .config
            .mode;
        // When nested, take the host session lock before chat state, then notifications.
        let mode = hooks.event_mode().unwrap_or(stored_mode);
        let approved = state.plan.approved;
        let feedback = state
            .plan
            .feedback
            .as_ref()
            .filter(|_| mode == ChatMode::Plan && !approved);
        let context = self
            .provider
            .mode_context(mode, approved, feedback.map(AsRef::as_ref));
        let feedback = context.as_ref().and(feedback).cloned();
        let token = Arc::new(());
        state.active = Some(ActiveTurn {
            token: token.clone(),
            request_id: request_id.into(),
            hooks,
            feedback,
        });
        Ok((
            TurnGuard {
                session: self,
                token: token.clone(),
                finished: false,
            },
            context,
            Callbacks {
                session: Arc::downgrade(self),
                token,
            },
        ))
    }

    pub fn record_approval(&self, turn: &Arc<()>, token: &Arc<()>, key: &str) -> bool {
        let mut state = self.state();
        let allowed = state.is_live(turn);
        if let Some(hooks) = state.current_hooks(turn) {
            hooks.with_notifications(|state, notifications| notifications.allow(state, token));
        }
        if allowed && !state.approved.iter().any(|tool| tool == key) {
            state.approved.push(key.into());
        }
        allowed
    }

    pub async fn wait_for_writes(&self) {
        // Only the turn's owner can add a write, including a final write after
        // provider stop. Each write has a deadline and releases its guard on drop.
        while self.state().writes != 0 {
            self.writes_finished.notified().await;
        }
    }

    fn interrupt(&self, state: &mut State) {
        if state.interrupt.is_some() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            state.must_stop = true;
            return;
        };
        let provider = self.provider.clone();
        let target = self.target.clone();
        let registry = self.registry.clone();
        let (result, waiting) = watch::channel(None);
        state.interrupt = Some(waiting.clone());
        runtime.spawn(async move {
            let success = matches!(
                tokio::time::timeout(INTERRUPT_LIMIT, provider.interrupt(&target)).await,
                Ok(Ok(()))
            );
            let _ = result.send(Some(success));
            // Disconnect has no end caller to perform the fallback stop.
            if !success && let Some(registry) = registry.upgrade() {
                let _gate = registry.lock(&target).await;
                let session = registry.sessions().get(&target).cloned();
                if let Some(session) = session
                    && session
                        .state()
                        .interrupt
                        .as_ref()
                        .is_some_and(|current| current.same_channel(&waiting))
                {
                    let _ = registry.stop_after_interrupt(&session).await;
                }
            }
        });
    }

    pub fn revoke(&self, ending: bool, token: Option<&Arc<()>>) -> bool {
        let mut state = self.state();
        if !ending
            && state
                .active
                .as_ref()
                .is_some_and(|turn| token.is_none_or(|token| !Arc::ptr_eq(&turn.token, token)))
        {
            return false;
        }
        state.ending |= ending;
        if state.clear_active_turn() {
            self.interrupt(&mut state);
        }
        true
    }

    pub async fn interrupt_turn(&self, turn: &Arc<()>) {
        {
            let mut state = self.state();
            if !state.is_live(turn) {
                return;
            }
            state.clear_active_turn();
            self.interrupt(&mut state);
        }
        self.join_interrupt().await;
    }

    pub async fn join_interrupt(&self) {
        let Some(mut waiting) = self.state().interrupt.clone() else {
            return;
        };
        let success = waiting
            .wait_for(Option::is_some)
            .await
            .is_ok_and(|value| *value == Some(true));
        let mut state = self.state();
        if state
            .interrupt
            .as_ref()
            .is_some_and(|current| current.same_channel(&waiting))
        {
            state.interrupt = None;
            state.must_stop |= !success;
        }
    }
}

/// Storage authority for one turn on one prepared host instance.
pub struct StorageOwner {
    // Keep an evicted provider's session alive for its turn's final writes.
    session: Arc<Session>,
    generation: Arc<()>,
    provider: String,
    session_id: Uuid,
    project_id: Uuid,
}

impl StorageOwner {
    fn owns_generation(&self, generations: &HashMap<TurnIdentity, Arc<()>>) -> bool {
        generations
            .get(&self.session.target)
            .is_some_and(|generation| Arc::ptr_eq(generation, &self.generation))
    }

    /// Append using the locked database identity and this turn's live authority.
    pub async fn append(
        &self,
        pool: &Pool,
        role: StorageRole,
        content: &str,
        content_blocks: Option<&Value>,
    ) -> anyhow::Result<Option<Uuid>> {
        self.write(pool, async |tx, row| {
            let message = NewMessage {
                conversation_id: &row.id.to_string(),
                role: match role {
                    StorageRole::User => "user",
                    StorageRole::Assistant => "assistant",
                },
                content,
                seq: None,
                tool_calls: None,
                content_blocks,
                metadata: None,
            };
            Ok(save_in(tx, &message).await?)
        })
        .await
    }

    pub(crate) async fn write<T>(
        &self,
        pool: &Pool,
        operation: impl AsyncFnOnce(&Transaction<'_>, SessionRow) -> anyhow::Result<T>,
    ) -> anyhow::Result<Option<T>> {
        let session = &self.session;
        let write = {
            let mut state = session.state();
            state.writes += 1;
            SessionWrite(session.clone())
        };
        let result = pool
            .transaction_finalizing_until(
                Instant::now() + PERSIST_LIMIT,
                PERSIST_LIMIT,
                None,
                false,
                async |tx| {
                    // Lock the session variables key, then the session row, then
                    // the attachment cleanup fence inside save_in.
                    // A destructive end after provider eviction has no registered
                    // session to drain. The row lock orders the durable changes.
                    let Some(row) =
                        lock_turn_row(tx, self.session_id, self.project_id, &self.provider).await?
                    else {
                        return Ok(None);
                    };
                    let Some(registry) = session.registry.upgrade() else {
                        return Ok(None);
                    };
                    // This comparison admits the write even if a new generation
                    // arrives while save_in waits for the cleanup fence.
                    if !self.owns_generation(&registry.storage_generations()) {
                        return Ok(None);
                    }
                    Ok(Some(operation(tx, row).await?))
                },
            )
            .await;
        drop(write);
        result
    }
}

impl Drop for StorageOwner {
    fn drop(&mut self) {
        if let Some(registry) = self.session.registry.upgrade() {
            let mut generations = registry.storage_generations();
            if self.owns_generation(&generations) {
                generations.remove(&self.session.target);
            }
        }
    }
}

/// The roles a live chat turn may append to conversation history.
pub enum StorageRole {
    User,
    Assistant,
}

/// Count an owned write until it returns, unwinds or is cancelled.
pub(super) struct SessionWrite(pub Arc<Session>);

impl Drop for SessionWrite {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.writes -= 1;
        if state.writes == 0 {
            self.0.writes_finished.notify_one();
        }
    }
}

pub(super) struct TurnGuard<'a> {
    session: &'a Session,
    token: Arc<()>,
    pub finished: bool,
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.session.state();
        if state
            .active
            .as_ref()
            .is_some_and(|turn| Arc::ptr_eq(&turn.token, &self.token))
        {
            state.clear_active_turn();
            if !self.finished {
                self.session.interrupt(&mut state);
            }
        }
    }
}

#[derive(Clone)]
pub struct Callbacks {
    pub(super) session: Weak<Session>,
    pub(super) token: Arc<()>,
}

impl Callbacks {
    /// Read the effective permission mode and plan approval for the active turn.
    pub fn permission_state(&self, request_id: &str) -> Result<(ChatMode, bool), ToolRefusal> {
        let session = self.session.upgrade().ok_or(ToolRefusal::Stopped)?;
        let state = session.state();
        let hooks = state.callback_hooks(&self.token, request_id)?;
        Ok((hooks.settled_mode()?, state.plan.approved))
    }

    /// Start a fresh plan while keeping the stored user mode as the ceiling.
    pub fn enter_plan(&self, request_id: &str) -> Result<(), ToolRefusal> {
        let session = self.session.upgrade().ok_or(ToolRefusal::Stopped)?;
        let mut state = session.state();
        let hooks = state.callback_hooks(&self.token, request_id)?.clone();
        state.plan.clear_approval();
        if !hooks.provider_mode(ChatMode::Plan, ChatMode::Plan.as_str()) {
            return Err(ToolRefusal::Stopped);
        }
        Ok(())
    }

    pub async fn prompt_delivered(&self, request_id: &str) -> Result<(), LifecycleError> {
        let session = self.session.upgrade().ok_or(LifecycleError::Unavailable)?;
        let hooks = self
            .hooks(request_id)
            .map_err(|_| LifecycleError::Unavailable)?;
        hooks.prompt_delivered().await?;
        let mut state = session.state();
        let active = state
            .active
            .as_mut()
            .filter(|turn| Arc::ptr_eq(&turn.token, &self.token))
            .ok_or(LifecycleError::Unavailable)?;
        if let Some(token) = active.feedback.take()
            && state
                .plan
                .feedback
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &token))
        {
            state.plan.clear_feedback();
        }
        Ok(())
    }

    pub(crate) fn provider_mode(
        &self,
        request_id: &str,
        mode: ChatMode,
        provider_mode_id: &str,
    ) -> bool {
        let Some(session) = self.session.upgrade() else {
            return false;
        };
        let state = session.state();
        state
            .callback_hooks(&self.token, request_id)
            .is_ok_and(|hooks| hooks.provider_mode(mode, provider_mode_id))
    }

    pub fn hooks(&self, request_id: &str) -> Result<TurnHooks, ToolRefusal> {
        let session = self.session.upgrade().ok_or(ToolRefusal::Stopped)?;
        let state = session.state();
        state.callback_hooks(&self.token, request_id).cloned()
    }
}
