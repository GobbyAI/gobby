use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use chrono::{DateTime, Utc};
use gobby_agents::{
    messaging::mailbox::provider_resume::ProviderErrorResume,
    turn::{
        QueuedPromptObservation, TurnEvidence,
        end_turn::end_turn,
        provider_failure::{self, ProviderFailure},
    },
};
use gobby_core::{
    comms_mirror_read::{CommsMirrorRead, Unbound},
    postgres_pool::Pool,
    route_family::BoxFut,
    voice::{AttachedVoice, VoiceError},
};
use gobby_ingress::handlers::responses::apply_debug_echo;
use gobby_sessions::{hook_rows::HookMutationScope, mutate::StatusSink, processor::Processor};
use gobby_workflows::event::{
    HookEvent, HookEventType, HookResponse, TurnDisposition, WaitResolution,
};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::provider_recovery::{RecoveryJobs, WakeBinding, recovery_admitted, still_admitted};
use crate::hook_handlers::stop::{
    EndTurn, FailureState, FailureTransition, RecoveryAttempt, StopPorts, WakeOutcome,
    resume_provider_failure,
};
use crate::hook_mirror_targets::resolve_mirror_targets;

struct NoAttachedVoice;

impl AttachedVoice for NoAttachedVoice {
    fn is_voice_mode(&self, _session_id: &str) -> bool {
        false
    }

    fn feed_attached_session<'a>(
        &'a self,
        _session_id: &'a str,
        _message: &'a Map<String, Value>,
        _complete: bool,
    ) -> BoxFut<'a, Result<(), VoiceError>> {
        Box::pin(async { Ok(()) })
    }
}

pub trait StopTerminal: Send + Sync {
    fn queued_prompt<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<QueuedPromptObservation>>>;
    fn record_submit<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn close_wait<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        resolution: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn staged_handoff<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn hold_composer<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>>;
}

/// Queues an admitted provider-error resume for its own seat, then wakes the seat.
pub trait ProviderResumeWake: Send + Sync {
    fn resume<'a>(&'a self, resume: ProviderErrorResume<'a>) -> BoxFut<'a, WakeOutcome>;
}

pub struct StopRuntime {
    pub pool: Arc<Pool>,
    pub status: StatusSink,
    pub processor: Arc<Processor>,
    pub terminal: Arc<dyn StopTerminal>,
    pub attached_speech: Option<Arc<gobby_voice::attached::AttachedSpeech>>,
    pub resume_wake: Arc<dyn ProviderResumeWake>,
}

#[derive(Clone)]
pub struct StopBinding {
    pub session: Uuid,
    pub scope: HookMutationScope,
    pub source: String,
    pub external_id: String,
}

#[derive(Clone)]
pub struct NativeStop {
    pub runtime: Arc<StopRuntime>,
    pub binding: Option<StopBinding>,
    pub jobs: Weak<RecoveryJobs>,
    pub comms_mirror_read: Option<Arc<dyn CommsMirrorRead>>,
    pub suppress_status: bool,
    pub debug_echo: bool,
    pub now: DateTime<Utc>,
}

impl NativeStop {
    fn binding(&self, session: Uuid) -> Option<WakeBinding<'_>> {
        self.binding
            .as_ref()
            .filter(|row| row.session == session)
            .map(|row| WakeBinding {
                session,
                scope: row.scope,
                source: &row.source,
                external_id: &row.external_id,
            })
    }
}

impl StopPorts for NativeStop {
    fn admitted_session(&self) -> Option<Uuid> {
        self.binding.as_ref().map(|row| row.session)
    }

    fn has_turn_lifecycle(&self) -> bool {
        true
    }

    fn suppress_stop_status(&self, _session: Uuid) -> bool {
        self.suppress_status
    }

    fn apply_stop_debug_echo(&self, response: &mut HookResponse) {
        apply_debug_echo(HookEventType::Stop, self.debug_echo, response);
    }

    fn complete_turn<'a>(
        &'a self,
        session: Uuid,
        expected: Option<&'a str>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if self.binding(session).is_none() {
                return Ok(());
            }
            let owner = self
                .jobs
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("Stop runtime is shutting down"))?;
            let ports = self.clone();
            let expected = expected.map(str::to_owned);
            owner.schedule(Duration::ZERO, async move {
                let Some(binding) = ports.binding(session) else {
                    return;
                };
                if !matches!(still_admitted(&ports.runtime.pool, binding).await, Ok(true)) {
                    return;
                }
                let comms = ports.comms_mirror_read.as_deref().unwrap_or(&Unbound);
                let speech = ports.runtime.attached_speech.as_ref();
                let voice: &dyn AttachedVoice = match speech {
                    Some(speech) => speech.as_ref(),
                    None => &NoAttachedVoice,
                };
                let targets = resolve_mirror_targets(comms, voice, binding.session).await;
                if !(targets.telegram || targets.voice) {
                    return;
                }
                // The listener read can yield while the captured session binding changes.
                if !matches!(still_admitted(&ports.runtime.pool, binding).await, Ok(true)) {
                    return;
                }
                let flush = ports.runtime.processor.complete_turn(session, expected.as_deref()).await;
                if let Some(speech) = speech {
                    let flushed = matches!(&flush, Ok(outcome) if outcome.flushed);
                    speech.finish_turn(&binding.session.to_string(), flushed);
                }
                match flush {
                    Ok(outcome) if outcome.flushed => {}
                    Ok(outcome) if outcome.error.as_deref() == Some("processor is stopped") => {
                        tracing::debug!(%session, "Turn transcript flush skipped: processor is stopped");
                    }
                    _ => tracing::warn!(%session, "Turn transcript flush failed"),
                }
            })
        })
    }

    fn end_turn(
        &self,
        session: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, anyhow::Result<EndTurn>> {
        Box::pin(async move {
            let Some(binding) = self.binding(session) else {
                return Ok(EndTurn::default());
            };
            if !still_admitted(&self.runtime.pool, binding).await? {
                return Ok(EndTurn::default());
            }
            let queued = match self.runtime.terminal.queued_prompt(binding).await {
                Ok(queued) => queued,
                Err(_) => {
                    tracing::warn!(%session, "Stop could not read the queued composer prompt");
                    None
                }
            };
            let queued_at = queued.as_ref().map(|prompt| prompt.submitted_at);
            let transition = end_turn(
                &self.runtime.pool,
                session,
                disposition,
                evidence,
                queued,
                self.runtime.status.clone(),
            )
            .await?;
            Ok(EndTurn {
                queued_prompt_started_at: queued_at.filter(|_| transition.queued_prompt_adopted),
            })
        })
    }

    fn record_queued_submit(
        &self,
        session: Uuid,
        started_at: DateTime<Utc>,
    ) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if let Some(binding) = self.binding(session) {
                self.runtime
                    .terminal
                    .record_submit(binding, started_at)
                    .await?;
            }
            Ok(())
        })
    }

    fn close_composer_wait(
        &self,
        session: Uuid,
        resolution: WaitResolution,
    ) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if let Some(binding) = self.binding(session) {
                self.runtime
                    .terminal
                    .close_wait(binding, resolution)
                    .await?;
            }
            Ok(())
        })
    }

    fn retire_hook_effects(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if let Some(row) = self.binding(session) {
                gobby_ingress::maintenance::retire_session_hook_effects(
                    &self.runtime.pool,
                    session,
                    row.scope,
                    row.source,
                    row.external_id,
                    self.now,
                )
                .await?;
            }
            Ok(())
        })
    }

    fn schedule_staged_handoff<'a>(
        &'a self,
        session: Uuid,
        event: &'a HookEvent,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if let Some(binding) = self.binding(session) {
                self.runtime.terminal.staged_handoff(binding, event).await?;
            }
            Ok(())
        })
    }

    fn block_composer(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if let Some(binding) = self.binding(session) {
                self.runtime.terminal.hold_composer(binding).await?;
            }
            Ok(())
        })
    }

    fn record_provider_failure<'a>(
        &'a self,
        session: Uuid,
        failure: ProviderFailure<'a>,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<FailureTransition>> {
        Box::pin(async move {
            let Some(binding) = self.binding(session) else {
                return Ok(FailureTransition::default());
            };
            if !still_admitted(&self.runtime.pool, binding).await? {
                return Ok(FailureTransition::default());
            }
            let transition = provider_failure::record_provider_failure(
                &self.runtime.pool,
                session,
                failure,
                evidence,
                self.runtime.status.clone(),
            )
            .await?;
            let failure = if transition.applied {
                self.current_provider_failure(session)
                    .await?
                    .filter(|failure| failure.generation == transition.generation)
            } else {
                None
            };
            Ok(FailureTransition {
                applied: transition.applied,
                failure,
            })
        })
    }

    fn schedule_recovery(
        &self,
        attempt: RecoveryAttempt,
        delay: Duration,
    ) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let owner = self
                .jobs
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("Stop runtime is shutting down"))?;
            let ports = self.clone();
            owner.schedule(delay, async move {
                if resume_provider_failure(attempt, &ports).await.is_err() {
                    tracing::warn!(session = %attempt.session, "Stop provider recovery failed");
                }
            })
        })
    }

    fn current_provider_failure(
        &self,
        session: Uuid,
    ) -> BoxFut<'_, anyhow::Result<Option<FailureState>>> {
        Box::pin(async move {
            let Some(row) = self.binding(session) else {
                return Ok(None);
            };
            let failure = provider_failure::current_provider_failure(
                &self.runtime.pool,
                session,
                row.scope,
                row.source,
                row.external_id,
            )
            .await?;
            Ok(failure.map(|failure| FailureState {
                generation: failure.generation,
                attempts: failure.attempts,
                terminal: failure.terminal,
                error_type: failure.error_type,
            }))
        })
    }

    fn wake_provider_recovery<'a>(
        &'a self,
        attempt: RecoveryAttempt,
        error_type: &'a str,
        prompt: &'a str,
    ) -> BoxFut<'a, anyhow::Result<WakeOutcome>> {
        Box::pin(async move {
            let Some(binding) = self.binding(attempt.session) else {
                return Ok(WakeOutcome::ScopeChanged);
            };
            if !recovery_admitted(&self.runtime.pool, binding, attempt).await? {
                return Ok(WakeOutcome::ScopeChanged);
            }
            let resume = ProviderErrorResume {
                session_id: attempt.session,
                generation: attempt.generation,
                attempts: attempt.attempts,
                error_type,
                prompt,
            };
            Ok(self.runtime.resume_wake.resume(resume).await)
        })
    }

    fn block_provider_failure(&self, attempt: RecoveryAttempt) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if let Some(binding) = self.binding(attempt.session)
                && still_admitted(&self.runtime.pool, binding).await?
            {
                provider_failure::block_provider_failure(
                    &self.runtime.pool,
                    attempt.session,
                    attempt.generation,
                    attempt.attempts,
                )
                .await?;
            }
            Ok(())
        })
    }
}
