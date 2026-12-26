use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::future::{AbortHandle, AbortRegistration, Abortable, join_all};
use gobby_agents::messaging::mailbox::{Message, WakeDispatcher, WakeOutcome};
use gobby_agents::messaging::wake::{LiveWake, WakeMethod};
use gobby_core::domain_error::DomainError;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryRefused, RecoveryRegistry, RecoverySlot, StepInput, StepOutput,
    StepTiming,
};
use gobby_core::route_family::BoxFut;
use gobby_sessions::StatusWorker;
use gobby_sessions::events::{StatusEffects, StatusTransition};
use gobby_sessions::mutate::STATUS_TRANSITION_OP;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::Notify;
use uuid::Uuid;

use super::storage;

pub(crate) const FAMILY: &str = "agents";
const TARGET: &str = "gobby.wake";
// The Python coordinator's bound for cancelling and settling running replays.
const SHUTDOWN_BOUND: Duration = Duration::from_secs(2);

pub(crate) fn owner_cut(_ctx: &FamilyContext) -> bool {
    // The agents cut must turn this cohort on with the native agents family.
    false
}

pub(crate) type Dispatch =
    dyn Fn(Uuid) -> BoxFut<'static, Result<LiveWake, DomainError>> + Send + Sync;

enum Gate {
    Pending(BTreeSet<Uuid>),
    Open(FenceCapture),
    Closed,
}

struct State {
    gate: Gate,
    running: HashMap<Uuid, AbortHandle>,
}

/// One replay admission gate and one running replay per recipient for this daemon.
pub(crate) struct WakeReplay {
    pool: Arc<Pool>,
    machine: Uuid,
    dispatch: Arc<Dispatch>,
    state: Mutex<State>,
    drained: Notify,
}

impl WakeReplay {
    pub(crate) fn new(pool: Arc<Pool>, machine: Uuid, dispatch: Arc<Dispatch>) -> Self {
        Self {
            pool,
            machine,
            dispatch,
            state: Mutex::new(State {
                gate: Gate::Pending(BTreeSet::new()),
                running: HashMap::new(),
            }),
            drained: Notify::new(),
        }
    }

    pub(crate) fn register(
        self: &Arc<Self>,
        registry: &RecoveryRegistry,
    ) -> Result<(), RecoveryRefused> {
        registry.register(
            FAMILY,
            RecoverySlot::WakeReplayOpen,
            StepTiming::EveryStart,
            self.clone(),
        )
    }

    /// Add replay to the same committed transition feed that already forwards communications.
    pub(crate) fn subscribe(self: &Arc<Self>, downstream: Arc<StatusWorker>) -> Arc<StatusWorker> {
        let replay = Arc::downgrade(self);
        let runtime = Handle::current();
        Arc::new(StatusWorker(Arc::new(move |op, params| {
            if op == STATUS_TRANSITION_OP
                && let Some(replay) = replay.upgrade()
                && let Ok(transition) = serde_json::from_value::<StatusTransition>(params.clone())
            {
                runtime.spawn(async move {
                    let session = transition.session_id;
                    let effects = StatusEffects {
                        session_id: session,
                        project_id: transition.project_id,
                        event: "",
                        transition: Some(transition),
                    };
                    if let Err(error) = replay.transition(effects).await {
                        tracing::warn!(target: TARGET, %session, %error, "committed wake replay failed");
                    }
                });
            }
            (downstream.0)(op, params);
        })))
    }

    pub(crate) async fn open(&self, fence: FenceCapture) -> Result<(), DomainError> {
        let stored = fence
            .clone()
            .scope(storage::recipients(&self.pool, self.machine))
            .await
            .map_err(DomainError::internal)?;
        self.open_snapshot(fence, stored).await
    }

    pub(super) async fn open_snapshot(
        &self,
        fence: FenceCapture,
        stored: Vec<Uuid>,
    ) -> Result<(), DomainError> {
        let recipients = {
            let mut state = self.state();
            let Gate::Pending(pending) = &mut state.gate else {
                return Ok(());
            };
            let mut recipients = std::mem::take(pending);
            recipients.extend(stored);
            state.gate = Gate::Open(fence);
            recipients
        };
        for result in join_all(recipients.into_iter().map(|session| self.request(session))).await {
            result?;
        }
        Ok(())
    }

    /// Offer a committed, wake-marked mailbox intent without ending or consuming the turn.
    pub(crate) async fn request(&self, session: Uuid) -> Result<Option<LiveWake>, DomainError> {
        self.attempt(session, None, None).await
    }

    pub(super) async fn transition(
        &self,
        effects: StatusEffects,
    ) -> Result<Option<LiveWake>, DomainError> {
        let Some(transition) = effects.transition else {
            return Ok(None);
        };
        if !matches!(transition.status.as_str(), "idle" | "paused" | "waiting") {
            return Ok(None);
        }
        self.attempt(
            transition.session_id,
            Some((&transition.status, transition.transitioned_at)),
            None,
        )
        .await
    }

    async fn attempt(
        &self,
        session: Uuid,
        transition: Option<(&str, DateTime<Utc>)>,
        message: Option<Uuid>,
    ) -> Result<Option<LiveWake>, DomainError> {
        let Some((fence, cancellation)) = self.admit(session, transition.is_some()) else {
            return Ok(None);
        };
        let _running = Running {
            replay: self,
            session,
        };
        let replay = fence.clone().scope(async {
            let reserved = storage::reserve(&self.pool, self.machine, session, transition, message)
                .await
                .map_err(DomainError::internal)?;
            if !reserved {
                return Ok(None);
            }
            fence
                .with_current_binding(&self.pool, || ())
                .map_err(DomainError::internal)?;
            (self.dispatch)(session).await.map(Some)
        });
        Abortable::new(replay, cancellation)
            .await
            .unwrap_or(Ok(None))
    }

    fn admit(
        &self,
        session: Uuid,
        queue_before_open: bool,
    ) -> Option<(FenceCapture, AbortRegistration)> {
        let mut state = self.state();
        let fence = match &mut state.gate {
            Gate::Open(fence) => fence.clone(),
            Gate::Pending(pending) => {
                if queue_before_open {
                    pending.insert(session);
                }
                return None;
            }
            Gate::Closed => return None,
        };
        if state.running.contains_key(&session) {
            return None;
        }
        let (abort, cancellation) = AbortHandle::new_pair();
        state.running.insert(session, abort);
        Some((fence, cancellation))
    }

    pub(crate) async fn pause(&self) -> Result<(), DomainError> {
        self.quiesce(false).await
    }

    pub(crate) async fn close(&self) -> Result<(), DomainError> {
        self.quiesce(true).await
    }

    async fn quiesce(&self, close: bool) -> Result<(), DomainError> {
        {
            let mut state = self.state();
            if close {
                state.gate = Gate::Closed;
            } else if matches!(state.gate, Gate::Open(_)) {
                state.gate = Gate::Pending(BTreeSet::new());
            }
            for abort in state.running.values() {
                abort.abort();
            }
        }
        tokio::time::timeout(SHUTDOWN_BOUND, async {
            loop {
                let drained = self.drained.notified();
                tokio::pin!(drained);
                drained.as_mut().enable();
                if self.state().running.is_empty() {
                    return;
                }
                drained.await;
            }
        })
        .await
        .map_err(DomainError::internal)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Running<'a> {
    replay: &'a WakeReplay,
    session: Uuid,
}

impl WakeDispatcher for WakeReplay {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            let mut outcomes = Vec::with_capacity(messages.len());
            for message in messages {
                let answer = self
                    .attempt(message.to_session, None, Some(message.id))
                    .await?;
                outcomes.push(WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered: matches!(answer, Some(LiveWake::Delivered(_))),
                    details: wake_details(answer),
                });
            }
            Ok(outcomes)
        })
    }
}

fn wake_details(answer: Option<LiveWake>) -> Value {
    let method_name = |method| match method {
        WakeMethod::NextCallContext => "next_call_context",
        WakeMethod::Terminal => "terminal",
        WakeMethod::WebChat => "web_chat",
        WakeMethod::Sdk => "sdk",
        WakeMethod::LiveWake => "live_wake",
    };
    match answer {
        Some(LiveWake::Delivered(method)) => {
            json!({"method": method_name(method), "delivered": true})
        }
        Some(LiveWake::Deferred(method, reason)) => {
            json!({"method": method.map(method_name), "decline_reason": reason, "delivered": false})
        }
        Some(LiveWake::Failed(method, reason)) => {
            json!({"method": method.map(method_name), "error_code": reason, "delivered": false})
        }
        Some(LiveWake::Indeterminate(method)) => {
            json!({"method": method_name(method), "error_code": "wake_indeterminate", "delivered": false})
        }
        None => json!({"delivered": false}),
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.replay.state().running.remove(&self.session);
        self.replay.drained.notify_waiters();
    }
}

impl NativeRecoveryStep for WakeReplay {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            self.open(self.pool.capture_fence())
                .await
                .map_err(|error| HookError::Ordinary {
                    message: error.to_string(),
                })?;
            Ok(StepOutput::Done)
        })
    }
}
