//! Provider clients retain a lookup, not a turn's authority.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use tokio::sync::{Notify, watch};

use super::interactions::{PERSIST_LIMIT, Pending, PlanState};
use super::ports::{HostPorts, StoredChat};
use super::{ProviderHost, Registry, UNAVAILABLE};
use crate::lifecycle::LifecycleError;
use crate::turn_hooks::{ToolRefusal, TurnHooks};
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
    pub root: Option<PathBuf>,
    pub approved: Vec<String>,
    pub ended_row: bool,
    pub must_stop: bool,
    pub ending: bool,
    pub plan: PlanState,
    pub pending: HashMap<String, Pending>,
    pub writes: usize,
    active: Option<ActiveTurn>,
    interrupt: Option<watch::Receiver<Option<bool>>>,
}

struct ActiveTurn {
    request_id: Arc<str>,
    hooks: TurnHooks,
    feedback: Option<Arc<str>>,
}

impl State {
    pub fn is_live(&self, request_id: &str) -> bool {
        !self.ending
            && !self.must_stop
            && self
                .active
                .as_ref()
                .is_some_and(|turn| turn.request_id.as_ref() == request_id)
    }

    pub fn active_request(&self) -> Option<Arc<str>> {
        self.active.as_ref().map(|turn| turn.request_id.clone())
    }
}

impl Session {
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
                root: row.project_root,
                approved: row.approved_tools,
                ended_row: row.ended,
                must_stop: false,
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

    pub fn callbacks(self: &Arc<Self>) -> Callbacks {
        Callbacks {
            session: Arc::downgrade(self),
        }
    }

    pub fn install<'a>(
        &'a self,
        request_id: &str,
        hooks: TurnHooks,
    ) -> Result<(TurnGuard<'a>, Option<String>), ToolRefusal> {
        let mut state = self.state();
        if state.active.is_some() || state.ending || state.must_stop {
            return Err(ToolRefusal::Stopped);
        }
        let mode = state
            .started
            .as_ref()
            .ok_or(ToolRefusal::Stopped)?
            .config
            .mode;
        let context = state.plan.context(mode);
        let feedback = context.as_ref().and_then(|_| state.plan.feedback.clone());
        // Each installation gets a distinct token, even for a reused client request id.
        let request_id = Arc::<str>::from(request_id);
        state.active = Some(ActiveTurn {
            request_id: request_id.clone(),
            hooks,
            feedback,
        });
        Ok((
            TurnGuard {
                session: self,
                request_id,
                finished: false,
            },
            context,
        ))
    }

    pub fn record_approval(&self, turn: &Arc<str>, key: &str) -> bool {
        let mut state = self.state();
        let allowed = state
            .active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(&active.request_id, turn));
        if allowed && !state.approved.iter().any(|tool| tool == key) {
            state.approved.push(key.into());
        }
        allowed
    }

    pub async fn wait_for_writes(&self) -> Result<(), String> {
        tokio::time::timeout(PERSIST_LIMIT, async {
            while self.state().writes != 0 {
                self.writes_finished.notified().await;
            }
        })
        .await
        .map_err(|_| UNAVAILABLE.into())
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
                    let _ = registry.stop(&session).await;
                }
            }
        });
    }

    pub fn revoke(&self, ending: bool, request: Option<&Arc<str>>) -> bool {
        let mut state = self.state();
        if !ending
            && state.active.as_ref().is_some_and(|turn| {
                request.is_none_or(|token| !Arc::ptr_eq(&turn.request_id, token))
            })
        {
            return false;
        }
        state.ending = ending;
        state.pending.clear();
        if state.active.take().is_some() {
            self.interrupt(&mut state);
        }
        true
    }

    pub async fn interrupt_turn(&self, turn: &str) {
        {
            let mut state = self.state();
            if !state.is_live(turn) {
                return;
            }
            state.active = None;
            state.pending.clear();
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

/// Count an owned write until it returns, unwinds or is cancelled.
pub(super) struct ApprovalWrite(pub Arc<Session>);

impl Drop for ApprovalWrite {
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
    request_id: Arc<str>,
    pub finished: bool,
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.session.state();
        if state
            .active
            .as_ref()
            .is_some_and(|turn| Arc::ptr_eq(&turn.request_id, &self.request_id))
        {
            state.active = None;
            state.pending.clear();
            if !self.finished {
                self.session.interrupt(&mut state);
            }
        }
    }
}

#[derive(Clone)]
pub struct Callbacks {
    pub(super) session: Weak<Session>,
}

impl Callbacks {
    pub async fn prompt_delivered(&self, request_id: &str) -> Result<(), LifecycleError> {
        let session = self.session.upgrade().ok_or(LifecycleError::Unavailable)?;
        let (request, hooks) = {
            let state = session.state();
            let active = state
                .active
                .as_ref()
                .filter(|turn| turn.request_id.as_ref() == request_id)
                .ok_or(LifecycleError::Unavailable)?;
            (active.request_id.clone(), active.hooks.clone())
        };
        hooks.prompt_delivered().await?;
        let mut state = session.state();
        let active = state
            .active
            .as_mut()
            .filter(|turn| Arc::ptr_eq(&turn.request_id, &request))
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

    pub fn hooks(&self, request_id: &str) -> Result<TurnHooks, ToolRefusal> {
        let session = self.session.upgrade().ok_or(ToolRefusal::Stopped)?;
        let state = session.state();
        state
            .active
            .as_ref()
            .filter(|turn| turn.request_id.as_ref() == request_id)
            .map(|turn| turn.hooks.clone())
            .ok_or(ToolRefusal::Stopped)
    }
}
