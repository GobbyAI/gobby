use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{Abortable, join_all};
use gobby_agents::messaging::mailbox::{Message, WakeDispatcher, WakeOutcome};
use gobby_agents::messaging::wake::{LiveWake, WakeMethod};
use gobby_core::config::exact_key_default;
use gobby_core::domain_error::DomainError;
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::{ConfigEpochPublisher, FamilyContext};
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
use tokio::sync::oneshot;
use uuid::Uuid;

use super::admission;
use super::scheduler::{Intent, Running, Scheduler};
use crate::wake_host::barrier_ids;

pub(crate) const FAMILY: &str = "agents";
const TARGET: &str = "gobby.wake";

pub(crate) fn owner_cut(_ctx: &FamilyContext) -> bool {
    // The agents cut must turn this cohort on with the native agents family.
    false
}

pub(crate) type Dispatch =
    dyn Fn(Uuid) -> BoxFut<'static, Result<LiveWake, DomainError>> + Send + Sync;

type Refresh = dyn Fn(Uuid) -> BoxFut<'static, Result<(), DomainError>> + Send + Sync;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FollowUp {
    Refresh,
    Backoff,
}

fn delay_range(config: &ConfigEpochPublisher) -> (Duration, Duration) {
    let epoch = config.current();
    let seconds = |key: &str, fallback| {
        epoch
            .active_values
            .get(key)
            .or_else(|| exact_key_default(key))
            .and_then(Value::as_u64)
            .filter(|seconds| (1..=u64::from(u32::MAX)).contains(seconds))
            .unwrap_or(fallback)
    };
    let min = Duration::from_secs(seconds(
        "session_lifecycle.wake_replay_delay.min_seconds",
        15,
    ));
    let max = Duration::from_secs(seconds(
        "session_lifecycle.wake_replay_delay.max_seconds",
        240,
    ));
    (min, max.max(min))
}

/// Committed wake replay for one daemon, through its shared live wake dispatcher.
#[derive(Clone)]
pub(crate) struct WakeReplay {
    pool: Arc<Pool>,
    machine: Uuid,
    dispatch: Arc<Dispatch>,
    scheduler: Arc<Scheduler>,
    transcript_refresh: Option<Arc<Refresh>>,
    retry_config: Option<Arc<ConfigEpochPublisher>>,
    include_web_chat: bool,
}

impl WakeReplay {
    pub(crate) fn new(pool: Arc<Pool>, machine: Uuid, dispatch: Arc<Dispatch>) -> Self {
        Self {
            pool,
            machine,
            dispatch,
            scheduler: Arc::new(Scheduler::new()),
            transcript_refresh: None,
            retry_config: None,
            include_web_chat: false,
        }
    }

    // The production binding is added with the native chat wake port.
    #[cfg(test)]
    pub(crate) fn with_web_chat_recheck(mut self, config: Arc<ConfigEpochPublisher>) -> Self {
        self.include_web_chat = true;
        self.retry_config = Some(config);
        self
    }

    pub(crate) fn with_transcript_refresh(
        mut self,
        refresh: impl Fn(Uuid) -> BoxFut<'static, Result<(), DomainError>> + Send + Sync + 'static,
        config: Arc<ConfigEpochPublisher>,
    ) -> Self {
        self.transcript_refresh = Some(Arc::new(refresh));
        self.retry_config = Some(config);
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
            .scope(admission::recipients(
                &self.pool,
                self.machine,
                self.include_web_chat,
            ))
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
        if let Some(config) = self.retry_config.clone() {
            let (report, answer) = oneshot::channel();
            let replay = self.clone();
            let task = fence.clone().scope(async move {
                let first = replay.dispatch_once(session, &intent, &fence).await;
                let follow_up = first
                    .as_ref()
                    .ok()
                    .copied()
                    .flatten()
                    .and_then(|answer| replay.wake_follow_up(answer));
                let _ = report.send(first);
                replay
                    .run_follow_ups(session, &fence, running, &config, follow_up)
                    .await;
            });
            tokio::spawn(Abortable::new(task, cancellation));
            return answer.await.unwrap_or(Ok(None));
        }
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

    async fn run_follow_ups(
        &self,
        session: Uuid,
        fence: &FenceCapture,
        mut running: Running,
        config: &ConfigEpochPublisher,
        mut follow_up: Option<FollowUp>,
    ) {
        let mut delay = Duration::ZERO;
        loop {
            if fence.with_current_binding(&self.pool, || ()).is_err() {
                return;
            }
            if follow_up == Some(FollowUp::Refresh)
                && let Some(refresh) = &self.transcript_refresh
            {
                match refresh(session).await {
                    Ok(()) => {
                        follow_up = self.follow_up(session, &Intent::Retry, fence, false).await;
                    }
                    Err(error) => {
                        tracing::warn!(target: TARGET, %session, %error, "transcript refresh failed before retrying wake");
                    }
                }
            }
            let intent = if follow_up.is_some() {
                let (min, max) = delay_range(config);
                delay = delay.saturating_mul(2).clamp(min, max);
                tokio::select! {
                    biased;
                    () = running.follow_up_ready() => running.next(),
                    () = tokio::time::sleep(delay) => Some(Intent::Retry),
                }
            } else {
                delay = Duration::ZERO;
                running.next()
            };
            let Some(intent) = intent else { return };
            let retry_pending = follow_up.is_some() && !matches!(intent, Intent::Retry);
            follow_up = self.follow_up(session, &intent, fence, retry_pending).await;
        }
    }

    async fn follow_up(
        &self,
        session: Uuid,
        intent: &Intent,
        fence: &FenceCapture,
        retry_pending: bool,
    ) -> Option<FollowUp> {
        match self.dispatch_once(session, intent, fence).await {
            Ok(Some(answer)) => self.wake_follow_up(answer),
            // A queued duplicate must not retire the outstanding unread retry.
            Ok(None) => retry_pending.then_some(FollowUp::Backoff),
            Err(error) => {
                tracing::warn!(target: TARGET, %session, %error, "follow-up wake replay failed");
                (retry_pending || matches!(intent, Intent::Retry)).then_some(FollowUp::Backoff)
            }
        }
    }

    async fn dispatch_once(
        &self,
        session: Uuid,
        intent: &Intent,
        fence: &FenceCapture,
    ) -> Result<Option<LiveWake>, DomainError> {
        if !admission::reserve(
            &self.pool,
            self.machine,
            session,
            intent,
            fence,
            self.include_web_chat,
        )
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

    fn wake_follow_up(&self, answer: LiveWake) -> Option<FollowUp> {
        match answer {
            LiveWake::Delivered(WakeMethod::WebChat)
            | LiveWake::Failed(Some(WakeMethod::WebChat), "no_live_web_chat_session")
            | LiveWake::Deferred(Some(WakeMethod::WebChat), "debounced" | "session_active")
                if self.include_web_chat =>
            {
                Some(FollowUp::Backoff)
            }
            _ if self.transcript_refresh.is_none() => None,
            LiveWake::Deferred(_, "session_active") => Some(FollowUp::Refresh),
            LiveWake::Deferred(
                _,
                "composer_occupied"
                | "composer_unconfirmed"
                | "pane_focused"
                | "send_keys_composer_not_idle"
                | "send_keys_target_unconfirmed"
                | "wake_dispatch_deadline",
            ) => Some(FollowUp::Backoff),
            _ => None,
        }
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
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            // A queued session that cannot be read cannot be held, so nobody is woken.
            if let Some(outcome) = input.outcome {
                barrier_ids(&outcome.queued_session_ids)?;
            }
            self.open(self.pool.capture_fence())
                .await
                .map_err(|error| HookError::Ordinary {
                    message: error.to_string(),
                })?;
            Ok(StepOutput::Done)
        })
    }
}
