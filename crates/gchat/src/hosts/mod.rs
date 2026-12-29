//! Shared host boundary for native chat providers.
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use gobby_core::route_family::BoxFut;
use gobby_sessions::approval_policy::global_approval_rules;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::turn_hooks::TurnPolicy;
use crate::turn_output::{STREAM_UNAVAILABLE as UNAVAILABLE, TurnStreamError};
use crate::ws_config::ChatMode;
use crate::ws_turn::{
    TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest, TurnSession,
};

mod acp;
pub use acp::{AcpProviderConfig, ConfiguredAcpHost};
mod agy;
pub use agy::{Host as AgyHost, LaunchConfig as AgyHostConfig};
pub mod claude;
pub mod codex;
mod connect_task;
mod droid;
pub mod interactions;
pub mod launch;
pub mod ports;
pub mod state;

use launch::ProviderLaunch;
use ports::{HostPorts, StoredChat};
use state::{Callbacks, STOP_LIMIT, Session};

pub enum StopOutcome {
    Stopped,
    AlreadyGone,
}

pub trait ProviderHost: Send + Sync {
    /// Report whether the next turn needs fresh launch inputs for this session.
    fn needs_new_launch(&self, _target: &TurnIdentity) -> bool {
        false
    }

    /// Check whether changing effort can replace the live provider without losing history.
    fn check_effort_relaunch<'a>(
        &'a self,
        _target: &'a TurnIdentity,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn sync_mode<'a>(&'a self, _target: &'a TurnIdentity, _mode: ChatMode) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    /// Render mode context while the chat state is locked. Implementations must
    /// be pure and include supplied feedback whenever they return context.
    fn mode_context(
        &self,
        mode: ChatMode,
        approved: bool,
        feedback: Option<&str>,
    ) -> Option<String> {
        interactions::managed_mode_context(mode, approved, feedback)
    }

    /// Keep ownership of a connect and any child it spawns until a checked stop
    /// confirms cleanup. The router may drop a pending start before calling stop.
    fn start<'a>(
        &'a self,
        _request: &'a TurnRequest,
        _launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn stream<'a>(
        &'a self,
        _request: &'a TurnRequest,
        _output: &'a mut TurnOutput<'_>,
        _callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async { Err(TurnStreamError::Internal) })
    }

    fn interrupt<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn switch_model<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn stop<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn stop_serving<'a>(
        &'a self,
        target: &'a TurnIdentity,
        deadline: Instant,
    ) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move {
            timeout_at(deadline, self.stop(target))
                .await
                .map_err(|_| UNAVAILABLE.to_owned())?
        })
    }
}

pub struct ChatHosts {
    ports: Arc<dyn HostPorts>,
    providers: HashMap<&'static str, Arc<dyn ProviderHost>>,
    registry: Arc<Registry>,
}

struct Registry {
    ports: Arc<dyn HostPorts>,
    sessions: Mutex<HashMap<TurnIdentity, Arc<Session>>>,
    // A provider can be evicted while its turn still owns final writes.
    storage_generations: Mutex<HashMap<TurnIdentity, Arc<()>>>,
    gates: Mutex<HashMap<TurnIdentity, Weak<AsyncMutex<()>>>>,
}

impl Registry {
    fn sessions(&self) -> MutexGuard<'_, HashMap<TurnIdentity, Arc<Session>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn storage_generations(&self) -> MutexGuard<'_, HashMap<TurnIdentity, Arc<()>>> {
        self.storage_generations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn lock(&self, target: &TurnIdentity) -> OwnedMutexGuard<()> {
        let gate = {
            let mut gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
            gates.retain(|_, gate| gate.strong_count() > 0);
            let slot = gates.entry(target.clone()).or_default();
            slot.upgrade().unwrap_or_else(|| {
                let gate = Arc::new(AsyncMutex::new(()));
                *slot = Arc::downgrade(&gate);
                gate
            })
        };
        gate.lock_owned().await
    }

    async fn stop(&self, session: &Session) -> Result<(), String> {
        let already_stopped = {
            let state = session.state();
            state.relaunch_pending && !state.must_stop
        };
        session.revoke(true, None);
        if !already_stopped {
            session.state().must_stop = true;
            Self::stop_provider(session).await?;
        }
        self.sessions().remove(&session.target);
        Ok(())
    }

    async fn stop_provider(session: &Session) -> Result<(), String> {
        session.join_interrupt().await;
        session.wait_for_writes().await;
        tokio::time::timeout(STOP_LIMIT, session.provider.stop(&session.target))
            .await
            .map_err(|_| UNAVAILABLE)?
            .map_err(|_| UNAVAILABLE)?;
        Ok(())
    }

    async fn end_serving(&self, target: &TurnIdentity, deadline: Instant) -> Result<(), String> {
        let live = self.sessions().get(target).cloned();
        if let Some(live) = live {
            live.revoke(true, None);
            live.state().must_stop = true;
        }
        // A retained serving retirement stays queued behind any in-flight target operation.
        let _gate = self.lock(target).await;
        self.storage_generations().remove(target);
        let session = self.sessions().get(target).cloned();
        if let Some(session) = session {
            session.revoke(true, None);
            session.state().must_stop = true;
            let now = Instant::now();
            let settle = now + deadline.saturating_duration_since(now) / 3;
            let _ = timeout_at(settle, async {
                session.join_interrupt().await;
                session.wait_for_writes().await;
            })
            .await;
            session.provider.stop_serving(target, deadline).await?;
            self.sessions().remove(target);
        }
        Ok(())
    }

    async fn retire(session: &Session) -> Result<(), String> {
        {
            let mut state = session.state();
            state.pending.clear();
            state.relaunch_pending = true;
            state.must_stop = true;
        }
        Self::stop_provider(session).await?;
        session.state().must_stop = false;
        Ok(())
    }

    async fn stop_after_interrupt(&self, session: &Session) -> Result<(), String> {
        if session.needs_relaunch() {
            Self::retire(session).await
        } else {
            self.stop(session).await
        }
    }

    async fn end(
        &self,
        target: &TurnIdentity,
        reason: TurnEnd,
        turn: Option<Arc<()>>,
    ) -> Result<(), String> {
        let _gate = self.lock(target).await;
        let ending = !matches!(reason, TurnEnd::Stop | TurnEnd::Superseded);
        let session = {
            let sessions = self.sessions();
            if ending {
                self.storage_generations().remove(target);
            }
            sessions
                .get(target)
                .filter(|session| session.revoke(ending, turn.as_ref()))
                .cloned()
        };
        if let Some(session) = session {
            session.join_interrupt().await;
            if ending {
                self.stop(&session).await?;
            } else if session.state().must_stop {
                self.stop_after_interrupt(&session).await?;
            }
        }
        let persisted = match reason {
            TurnEnd::Clear => self.ports.clear(target).await,
            TurnEnd::Delete => self.ports.expire(target).await,
            _ => Ok(true),
        };
        if !persisted.map_err(|_| UNAVAILABLE)? {
            return Err(UNAVAILABLE.into());
        }
        Ok(())
    }

    async fn current(&self, target: &TurnIdentity) -> Result<Option<Arc<Session>>, String> {
        let session = self.sessions().get(target).cloned();
        if let Some(current) = &session {
            current.join_interrupt().await;
            let must_stop = current.state().must_stop;
            if must_stop && !current.needs_relaunch() {
                self.stop(current).await?;
                return Ok(None);
            }
        }
        Ok(session)
    }

    async fn ready(&self, target: &TurnIdentity) -> Result<Option<Arc<Session>>, String> {
        Ok(self.current(target).await?.filter(|session| {
            let ready = session.state().host_ready();
            ready && !session.needs_relaunch()
        }))
    }
}

// Keep the identity reserved until a partial start has been stopped.
struct Starting {
    registry: Arc<Registry>,
    session: Arc<Session>,
    gate: Option<OwnedMutexGuard<()>>,
    retain_session: bool,
}

#[derive(Default)]
struct RelaunchSelection<'a> {
    model: Option<&'a str>,
    effort: Option<&'a str>,
    check_live_history: bool,
}

fn launch_effort(effort: &str) -> Option<&str> {
    (effort != "auto").then_some(effort)
}

impl Starting {
    async fn retire(&mut self) -> Result<(), String> {
        // Keep the same checked stop and gate if the preparation waiter is dropped.
        let gate = self.gate.take();
        let session = self.session.clone();
        session.state().preparation_stop_failed = true;
        let (gate, result) = tokio::spawn(async move {
            let result = Registry::retire(&session).await;
            if result.is_ok() {
                session.state().preparation_stop_failed = false;
            }
            (gate, result)
        })
        .await
        .map_err(|_| UNAVAILABLE)?;
        self.gate = gate;
        self.session.state().preparation_stop_failed = false;
        result
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        if let Some(gate) = self.gate.take() {
            self.session.state().must_stop = true;
            let registry = self.registry.clone();
            let session = self.session.clone();
            let retain_session = self.retain_session;
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _gate = gate;
                    let result = if retain_session {
                        Registry::retire(&session).await
                    } else {
                        registry.stop(&session).await
                    };
                    if result.is_err() {
                        session.state().preparation_stop_failed = true;
                    }
                });
            }
        }
    }
}

impl ChatHosts {
    pub fn new(ports: Arc<dyn HostPorts>) -> Self {
        Self::with_providers(
            ports,
            HashMap::from([
                (
                    "claude",
                    Arc::new(claude::Unavailable) as Arc<dyn ProviderHost>,
                ),
                ("codex", Arc::new(codex::Unavailable)),
                ("grok", Arc::new(acp::Host)),
                ("droid", Arc::new(droid::Host::default())),
                ("agy", Arc::new(agy::Unavailable)),
            ]),
        )
    }

    pub fn with_providers(
        ports: Arc<dyn HostPorts>,
        providers: HashMap<&'static str, Arc<dyn ProviderHost>>,
    ) -> Self {
        Self {
            ports: ports.clone(),
            providers,
            registry: Arc::new(Registry {
                ports,
                sessions: Mutex::default(),
                storage_generations: Mutex::default(),
                gates: Mutex::default(),
            }),
        }
    }

    fn session(&self, target: &TurnIdentity) -> Option<Arc<Session>> {
        self.registry.sessions().get(target).cloned()
    }

    async fn read(
        &self,
        conversation: &str,
        hint: Option<&str>,
    ) -> Result<Option<StoredChat>, String> {
        let row = self
            .ports
            .read(conversation, hint)
            .await
            .map_err(|_| UNAVAILABLE)?;
        Ok(row.filter(|row| {
            row.target.conversation_id == conversation
                && hint.is_none_or(|id| row.target.session_id == id)
        }))
    }

    async fn read_for_target(&self, target: &TurnIdentity) -> Result<StoredChat, String> {
        let row = self
            .read(&target.conversation_id, Some(&target.session_id))
            .await?;
        if let Some(row) = row.filter(|row| row.target == *target) {
            return Ok(row);
        }
        if let Some(session) = self.session(target) {
            self.registry.stop(&session).await?;
        }
        Err(UNAVAILABLE.into())
    }

    pub async fn switch_model(&self, target: &TurnIdentity, model: &str) -> Result<(), String> {
        self.switch_model_inner(target, model, false).await
    }

    pub async fn sync_live_mode(&self, target: &TurnIdentity, mode: ChatMode) {
        let _gate = self.registry.lock(target).await;
        let Some(session) = self.session(target) else {
            return;
        };
        {
            let mut state = session.state();
            if let Some(started) = &mut state.started
                && started.config.mode != mode
            {
                started.config.mode = mode;
                state.plan.set_mode(mode);
            }
        }
        session.provider.sync_mode(target, mode).await;
    }

    async fn switch_model_inner(
        &self,
        target: &TurnIdentity,
        model: &str,
        defer_relaunch: bool,
    ) -> Result<(), String> {
        let gate = self.registry.lock(target).await;
        let session = self.registry.ready(target).await?.ok_or(UNAVAILABLE)?;
        if defer_relaunch {
            let mut switching = Starting {
                registry: self.registry.clone(),
                session: session.clone(),
                gate: Some(gate),
                retain_session: true,
            };
            let result = session.provider.switch_model(target, model).await;
            // Keep the registry locked through publication on normal completion.
            let _gate = switching.gate.take();
            result.map_err(|_| UNAVAILABLE)?;
            if !session.needs_relaunch() {
                session.state().model = Some(model.into());
            }
            return Ok(());
        }
        session
            .provider
            .switch_model(target, model)
            .await
            .map_err(|_| UNAVAILABLE)?;
        session.state().model = Some(model.into());
        if self.ports.set_context_route(target, model).await.is_err() {
            tracing::warn!("Chat context route persistence failed");
        }
        Ok(())
    }

    pub fn callbacks(&self, target: &TurnIdentity) -> Option<Callbacks> {
        self.session(target).and_then(|session| session.callbacks())
    }

    async fn relaunch(
        &self,
        request: &TurnRequest,
        mut row: StoredChat,
        name: &str,
        session: Arc<Session>,
        gate: OwnedMutexGuard<()>,
        selection: RelaunchSelection<'_>,
    ) -> Result<TurnSession, String> {
        let (needs_stop, model, kept_effort) = {
            let state = session.state();
            if state.active_token().is_some() || state.ending {
                return Err(UNAVAILABLE.into());
            }
            (
                !state.relaunch_pending || state.must_stop,
                state.model.clone(),
                state.reasoning_effort.clone(),
            )
        };
        if needs_stop && selection.check_live_history {
            session
                .provider
                .check_effort_relaunch(&session.target)
                .await?;
        }
        let mut starting = Starting {
            registry: self.registry.clone(),
            session: session.clone(),
            gate: Some(gate),
            retain_session: true,
        };
        if needs_stop && let Err(error) = starting.retire().await {
            starting.gate.take();
            return Err(error);
        }
        // Launch resolution does not start the provider. Cancellation here
        // leaves the confirmed stop available to the next prepare.
        let gate = starting.gate.take();
        let mut request = request.clone();
        row.model = selection
            .model
            .map(str::to_owned)
            .or(model)
            .or_else(|| request.model.clone())
            .or(row.model);
        request.model.clone_from(&row.model);
        let config = request
            .live_config
            .get_or_insert_with(|| row.config.clone());
        if config.mode.level() < row.config.mode.level() {
            row.config.mode = config.mode;
        } else {
            config.mode = row.config.mode;
        }
        let mut launch = self
            .ports
            .launch(name, &request, &row)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let effort = selection
            .effort
            .map(str::to_owned)
            .or(kept_effort)
            .or(launch.reasoning_effort);
        launch.reasoning_effort = effort.as_deref().and_then(launch_effort).map(str::to_owned);
        let effective_mode = launch.permission_mode;
        starting.gate = gate;
        let result = session.provider.start(&request, launch).await;
        if let Ok(started) = result
            && started.config.provider.as_deref() == Some(name)
        {
            if let Err(error) = self
                .activate_prepared(&session, row.ended, row.cleared_external_id.as_deref())
                .await
            {
                starting.gate.take();
                return Err(error);
            }
            {
                let mut state = session.state();
                if state
                    .started
                    .as_ref()
                    .is_some_and(|previous| previous.config.mode != effective_mode)
                {
                    state.plan.set_mode(effective_mode);
                }
                state.reasoning_effort = effort;
                if selection.model.is_some() {
                    state.model = row.model;
                }
                state.started = Some(started.clone());
                state.relaunch_pending = false;
            }
            starting.gate.take();
            return Ok(started);
        }
        let stopped = starting.retire().await;
        starting.gate.take();
        stopped?;
        Err(UNAVAILABLE.into())
    }
    async fn prepare_selected(
        &self,
        request: &TurnRequest,
        web: bool,
        effort: Option<&str>,
    ) -> Result<(TurnSession, bool), String> {
        let target = &request.target;
        let gate = self.registry.lock(target).await;
        let mut current = self.registry.current(target).await?;
        let row = self.read_for_target(target).await?;
        if let Some(live) = &current {
            let stale = {
                let state = live.state();
                state.ending || state.root != row.project_root || row.cleared_external_id.is_some()
            };
            if stale {
                self.registry.stop(live).await?;
                current = None;
            }
        }
        let name = request
            .provider
            .as_deref()
            .or_else(|| request.pending.as_ref()?.provider.as_deref())
            .or_else(|| request.live_config.as_ref()?.provider.as_deref())
            .or(row.config.provider.as_deref())
            .ok_or(UNAVAILABLE)?;
        let (&name, provider) = self.providers.get_key_value(name).ok_or(UNAVAILABLE)?;
        if let Some(live) = current {
            if !Arc::ptr_eq(&live.provider, provider) {
                return Err(UNAVAILABLE.into());
            }
            let needs_relaunch = live.needs_relaunch();
            let effort_changed = effort.is_some_and(|effort| {
                live.state()
                    .reasoning_effort
                    .as_deref()
                    .and_then(launch_effort)
                    != launch_effort(effort)
            });
            if needs_relaunch || effort_changed {
                let selection = RelaunchSelection {
                    model: if web { request.model.as_deref() } else { None },
                    effort,
                    check_live_history: effort_changed && !needs_relaunch,
                };
                return self
                    .relaunch(request, row, name, live, gate, selection)
                    .await
                    .map(|started| (started, true));
            }
            self.activate_prepared(&live, row.ended, row.cleared_external_id.as_deref())
                .await?;
            let mut state = live.state();
            if let Some(effort) = effort {
                state.reasoning_effort = Some(effort.into());
            }
            let mut started = state.started.clone().ok_or(UNAVAILABLE)?;
            if let Some(config) = &request.live_config {
                if config.mode != started.config.mode {
                    state.plan.set_mode(config.mode);
                }
                started.config = config.clone();
                started.config.provider = Some(name.into());
            }
            started.message_id = request
                .message_id
                .clone()
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            state.started = Some(started.clone());
            return Ok((started, false));
        }
        let mut launch = self
            .ports
            .launch(name, request, &row)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let effort = effort.map(str::to_owned).or(launch.reasoning_effort);
        launch.reasoning_effort = effort.as_deref().and_then(launch_effort).map(str::to_owned);
        let ended = row.ended;
        let cleared_external_id = row.cleared_external_id.clone();
        let session = Arc::new(Session::new(
            provider.clone(),
            self.ports.clone(),
            row,
            Arc::downgrade(&self.registry),
        ));
        {
            let mut sessions = self.registry.sessions();
            self.registry.storage_generations().remove(target);
            sessions.insert(target.clone(), session.clone());
        }
        let mut starting = Starting {
            registry: self.registry.clone(),
            session: session.clone(),
            gate: Some(gate),
            retain_session: false,
        };
        let result = provider.start(request, launch).await;
        let Ok(started) = result else {
            // A provider may have retained an unconfirmed child. Keep its
            // registry slot unavailable until a later operation confirms stop.
            session.state().must_stop = true;
            starting.gate.take();
            return Err(UNAVAILABLE.into());
        };
        if started.config.provider.as_deref() != Some(name) {
            let stopped = self.registry.stop(&session).await;
            starting.gate.take();
            stopped?;
            return Err(UNAVAILABLE.into());
        }
        if let Err(error) = self
            .activate_prepared(&session, ended, cleared_external_id.as_deref())
            .await
        {
            starting.gate.take();
            return Err(error);
        }
        {
            let mut state = session.state();
            state.started = Some(started.clone());
            state.reasoning_effort = effort;
            if web && let Some(model) = &request.model {
                state.model = Some(model.clone());
            }
        }
        starting.gate.take();
        Ok((started, true))
    }

    /// The registry gate is held and the provider has already started. The
    /// caller can bind turn storage as soon as preparation returns.
    async fn activate_prepared(
        &self,
        session: &Arc<Session>,
        ended: bool,
        cleared_external_id: Option<&str>,
    ) -> Result<(), String> {
        if ended || cleared_external_id.is_some() {
            let activated = self
                .ports
                .activate(&session.target, cleared_external_id)
                .await;
            if !matches!(activated, Ok(true)) {
                self.registry.stop(session).await?;
                return Err(UNAVAILABLE.into());
            }
        }
        Ok(())
    }
}

fn wrap_injected_context(plan: Option<&str>, carried: Option<&str>) -> Option<String> {
    const TAG: &[u8] = b"gobby-context";
    let plan = plan.filter(|text| !text.is_empty());
    let carried = carried.filter(|text| !text.is_empty());
    let body = match (plan, carried) {
        (Some(plan), Some(carried)) => Cow::Owned(format!("{plan}\n\n{carried}")),
        (Some(body), None) | (None, Some(body)) => Cow::Borrowed(body),
        (None, None) => return None,
    };

    let mut wrapped = String::from("<gobby-context>\n");
    let mut copied = 0;
    for (angle, _) in body.match_indices('<') {
        let after = body[angle + 1..].trim_start_matches(|ch: char| ch.is_ascii_whitespace());
        let after = after.strip_prefix('/').map_or(after, |text| {
            text.trim_start_matches(|ch: char| ch.is_ascii_whitespace())
        });
        if let Some((name, suffix)) = after.as_bytes().split_at_checked(TAG.len())
            && name.eq_ignore_ascii_case(TAG)
            && suffix
                .first()
                .is_none_or(|byte| matches!(*byte, b'>' | b'/') || byte.is_ascii_whitespace())
        {
            wrapped.push_str(&body[copied..angle]);
            wrapped.push_str("&lt;");
            copied = angle + 1;
        }
    }
    wrapped.push_str(&body[copied..]);
    wrapped.push_str("\n</gobby-context>");
    Some(wrapped)
}

impl TurnHost for ChatHosts {
    fn storage_owner(&self, target: &TurnIdentity) -> Option<state::StorageOwner> {
        // Mint under the same lock that serializes replacement and explicit end.
        let sessions = self.registry.sessions();
        sessions.get(target)?.begin_storage(&self.registry)
    }

    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            Ok(self
                .read(conversation, session_hint)
                .await?
                .map(|row| row.target))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            self.prepare_with_host_status(request)
                .await
                .map(|(session, _)| session)
        })
    }

    fn prepare_with_host_status<'a>(
        &'a self,
        request: &'a TurnRequest,
    ) -> BoxFut<'a, Result<(TurnSession, bool), String>> {
        Box::pin(self.prepare_selected(request, false, None))
    }

    fn prepare_with_effort<'a>(
        &'a self,
        request: &'a TurnRequest,
        effort: Option<&'a str>,
    ) -> BoxFut<'a, Result<(TurnSession, bool), String>> {
        Box::pin(self.prepare_selected(request, true, effort))
    }

    fn switch_turn_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(self.switch_model_inner(target, model, true))
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let gate = self.registry.lock(&request.target).await;
            let session = self
                .registry
                .ready(&request.target)
                .await
                .map_err(|_| TurnStreamError::Internal)?
                .ok_or(TurnStreamError::Internal)?;
            let row = self
                .read_for_target(&request.target)
                .await
                .map_err(|_| TurnStreamError::Internal)?;
            let workspace_changed = session.state().root != row.project_root;
            if workspace_changed || row.ended || row.cleared_external_id.is_some() {
                self.registry
                    .stop(&session)
                    .await
                    .map_err(|_| TurnStreamError::Internal)?;
                return Err(TurnStreamError::Internal);
            }
            let (mut guard, context, callbacks) = session
                .install(&request.request_id, output.hooks())
                .map_err(|_| TurnStreamError::Internal)?;
            output.bind_callbacks(callbacks.clone());
            drop(gate);
            let mut adjusted;
            let request = if let Some(injected) =
                wrap_injected_context(context.as_deref(), request.injected_context.as_deref())
            {
                adjusted = request.clone();
                adjusted.injected_context = Some(injected);
                &adjusted
            } else {
                request
            };
            let result = session.provider.stream(request, output, callbacks).await;
            guard.finished = true;
            result
        })
    }

    fn live_model(&self, target: &TurnIdentity) -> Option<String> {
        self.session(target)
            .and_then(|session| session.state().model.clone())
    }

    fn preparation_selection(
        &self,
        target: &TurnIdentity,
    ) -> Option<crate::ws_turn::PreparationSelection> {
        let session = self.session(target)?;
        let needs_relaunch = session.needs_relaunch();
        let state = session.state();
        Some(crate::ws_turn::PreparationSelection {
            model: state.model.clone(),
            reasoning_effort: state.reasoning_effort.clone(),
            needs_relaunch,
        })
    }

    fn cancel_preparation<'a>(
        &'a self,
        target: &'a TurnIdentity,
        selection: Option<&'a crate::ws_turn::PreparationSelection>,
        configuration_changed: bool,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            // Starting's cleanup owns this gate until it confirms the process stopped.
            let _gate = self.registry.lock(target).await;
            let Some(session) = self.session(target) else {
                return Ok(());
            };
            if std::mem::take(&mut session.state().preparation_stop_failed) {
                return Err(UNAVAILABLE.into());
            }
            let Some(selection) = selection else {
                return self.registry.stop(&session).await;
            };
            let needs_relaunch = session.needs_relaunch();
            let already_stopped = {
                let mut state = session.state();
                if state.model == selection.model
                    && state.reasoning_effort == selection.reasoning_effort
                    && !state.must_stop
                    && !needs_relaunch
                    && !selection.needs_relaunch
                    && !configuration_changed
                {
                    return Ok(());
                }
                state.model = selection.model.clone();
                state.reasoning_effort = selection.reasoning_effort.clone();
                state.relaunch_pending && !state.must_stop
            };
            if !already_stopped {
                Registry::retire(&session).await?;
            }
            Ok(())
        })
    }

    fn publish_preparation_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        self.ports.set_context_route(target, model)
    }

    fn tool_policy(&self, target: &TurnIdentity) -> TurnPolicy {
        let Some(session) = self.session(target) else {
            return TurnPolicy::default();
        };
        let global_rules = self
            .ports
            .global_rules()
            .filter(serde_json::Value::is_array)
            .map(|rules| global_approval_rules(Some(&rules)))
            .unwrap_or_default();
        let state = session.state();
        if !state.host_ready() {
            return TurnPolicy::default();
        }
        TurnPolicy {
            global_rules,
            project_root: state.root.clone(),
            approved_tools: state.approved.clone(),
        }
    }

    fn end<'a>(
        &'a self,
        target: &'a TurnIdentity,
        reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        let registry = self.registry.clone();
        // Capture the turn before the caller can drop this future or start another.
        let turn = self
            .session(target)
            .and_then(|session| session.state().active_token());
        let target = target.clone();
        Box::pin(async move {
            tokio::spawn(async move { registry.end(&target, reason, turn).await })
                .await
                .map_err(|_| UNAVAILABLE.to_owned())?
        })
    }

    fn end_serving<'a>(
        &'a self,
        target: &'a TurnIdentity,
        deadline: Instant,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(self.registry.end_serving(target, deadline))
    }
}

#[cfg(test)]
use crate::ws_decisions::{DecisionHost, DecisionOutcome, DecisionRequest};
#[cfg(test)]
use crate::ws_reconnect::{ReconnectHost, ReconnectSnapshot};

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::preparation_test_host;
