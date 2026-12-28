use std::sync::Arc;

use futures_util::future::{Abortable, join_all};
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
use uuid::Uuid;

use super::admission;
use super::scheduler::{Intent, Scheduler};

pub(crate) const FAMILY: &str = "agents";
const TARGET: &str = "gobby.wake";

pub(crate) fn owner_cut(_ctx: &FamilyContext) -> bool {
    // The agents cut must turn this cohort on with the native agents family.
    false
}

pub(crate) type Dispatch =
    dyn Fn(Uuid) -> BoxFut<'static, Result<LiveWake, DomainError>> + Send + Sync;

/// Committed wake replay for one daemon, through its shared live wake dispatcher.
pub(crate) struct WakeReplay {
    pool: Arc<Pool>,
    machine: Uuid,
    dispatch: Arc<Dispatch>,
    scheduler: Scheduler,
}

impl WakeReplay {
    pub(crate) fn new(pool: Arc<Pool>, machine: Uuid, dispatch: Arc<Dispatch>) -> Self {
        Self {
            pool,
            machine,
            dispatch,
            scheduler: Scheduler::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn with_transcript_refresh(
        self,
        _refresh: impl Fn(Uuid) -> BoxFut<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        self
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
        fence
            .with_current_binding(&self.pool, || ())
            .map_err(DomainError::internal)?;
        let stored = fence
            .clone()
            .scope(admission::recipients(&self.pool, self.machine))
            .await
            .map_err(DomainError::internal)?;
        self.open_snapshot(fence, stored).await
    }

    pub(super) async fn open_snapshot(
        &self,
        fence: FenceCapture,
        stored: Vec<Uuid>,
    ) -> Result<(), DomainError> {
        let recipients = fence
            .with_current_binding(&self.pool, || self.scheduler.open(fence.clone(), stored))
            .map_err(DomainError::internal)?;
        join_all(recipients.into_iter().map(|session| async move {
            if let Err(error) = self.attempt(session, Intent::Startup).await {
                tracing::warn!(target: TARGET, %session, %error, "startup wake replay failed");
            }
        }))
        .await;
        Ok(())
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
            Intent::Turn {
                status: transition.status,
                at: transition.transitioned_at,
            },
        )
        .await
    }

    async fn attempt(
        &self,
        session: Uuid,
        intent: Intent,
    ) -> Result<Option<LiveWake>, DomainError> {
        let Some((fence, cancellation, mut running)) = self.scheduler.admit(session, &intent)
        else {
            return Ok(None);
        };
        let replay = fence.clone().scope(async {
            let answer = self.dispatch_once(session, &intent, &fence).await;
            while let Some(repeat) = running.next() {
                if let Err(error) = self.dispatch_once(session, &repeat, &fence).await {
                    tracing::warn!(target: TARGET, %session, %error, "follow-up wake replay failed");
                }
            }
            answer
        });
        Abortable::new(replay, cancellation)
            .await
            .unwrap_or(Ok(None))
    }

    async fn dispatch_once(
        &self,
        session: Uuid,
        intent: &Intent,
        fence: &FenceCapture,
    ) -> Result<Option<LiveWake>, DomainError> {
        if !admission::reserve(&self.pool, self.machine, session, intent, fence)
            .await
            .map_err(DomainError::internal)?
        {
            return Ok(None);
        }
        fence
            .with_current_binding(&self.pool, || ())
            .map_err(DomainError::internal)?;
        (self.dispatch)(session).await.map(Some)
    }

    pub(crate) async fn pause(&self) -> Result<(), DomainError> {
        self.scheduler.quiesce(false).await
    }

    pub(crate) async fn close(&self) -> Result<(), DomainError> {
        self.scheduler.quiesce(true).await
    }
}

impl WakeDispatcher for WakeReplay {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            let mut outcomes = Vec::with_capacity(messages.len());
            for message in messages {
                let intent = Intent::Notice {
                    id: message.id,
                    at: message.sent_at,
                };
                let (delivered, details) = match self.attempt(message.to_session, intent).await {
                    Ok(answer) => (
                        matches!(answer, Some(LiveWake::Delivered(_))),
                        wake_details(answer),
                    ),
                    Err(error) => {
                        tracing::warn!(target: TARGET, session = %message.to_session, %error, "notice wake failed");
                        (
                            false,
                            json!({"error_code": "wake_dispatch_failed", "delivered": false}),
                        )
                    }
                };
                outcomes.push(WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered,
                    details,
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
