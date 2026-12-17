use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_agents::turn::{TurnEvidence, provider_failure::ProviderFailure};
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{
    HookEvent, HookEventType, HookResponse, TurnDisposition, WaitResolution,
};
use uuid::Uuid;

use super::unavailable;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MirrorTargets {
    pub telegram: bool,
    pub voice: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EndTurn {
    pub queued_prompt_started_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryAttempt {
    pub session: Uuid,
    pub generation: i64,
    pub attempts: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FailureState {
    pub generation: i64,
    pub attempts: u64,
    pub terminal: bool,
    pub error_type: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FailureTransition {
    pub applied: bool,
    pub failure: Option<FailureState>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeOutcome {
    Delivered,
    SessionActive,
    Failed,
}

/// Host owners bound to one admitted hook delivery, or to its queued recovery.
pub trait StopPorts: Send + Sync {
    fn admitted_session(&self) -> Option<Uuid>;
    fn has_turn_lifecycle(&self) -> bool;
    fn suppress_stop_status(&self, session: Uuid) -> bool;
    fn mirror_targets(&self, session: Uuid) -> MirrorTargets;
    fn apply_stop_debug_echo(&self, response: &mut HookResponse);

    fn complete_turn<'a>(
        &'a self,
        session: Uuid,
        expected: Option<&'a str>,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn end_turn(
        &self,
        session: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, anyhow::Result<EndTurn>>;
    fn record_queued_submit(
        &self,
        session: Uuid,
        started_at: DateTime<Utc>,
    ) -> BoxFut<'_, anyhow::Result<()>>;
    fn close_composer_wait(
        &self,
        session: Uuid,
        resolution: WaitResolution,
    ) -> BoxFut<'_, anyhow::Result<()>>;
    fn retire_hook_effects(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<()>>;
    fn schedule_staged_handoff<'a>(
        &'a self,
        session: Uuid,
        event: &'a HookEvent,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn block_composer(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<()>>;
    fn record_provider_failure<'a>(
        &'a self,
        session: Uuid,
        failure: ProviderFailure<'a>,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<FailureTransition>>;
    fn schedule_recovery(
        &self,
        attempt: RecoveryAttempt,
        delay: Duration,
    ) -> BoxFut<'_, anyhow::Result<()>>;
    fn current_provider_failure(
        &self,
        session: Uuid,
    ) -> BoxFut<'_, anyhow::Result<Option<FailureState>>>;
    fn wake_provider_recovery<'a>(
        &'a self,
        attempt: RecoveryAttempt,
        error_type: &'a str,
        prompt: &'a str,
    ) -> BoxFut<'a, anyhow::Result<WakeOutcome>>;
    fn block_provider_failure(&self, attempt: RecoveryAttempt) -> BoxFut<'_, anyhow::Result<()>>;
}

pub async fn stop(
    _event: &mut HookEvent,
    _ports: &impl StopPorts,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::Stop))
}

pub async fn interrupt(
    _event: &mut HookEvent,
    _ports: &impl StopPorts,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::Interrupt))
}

pub async fn stop_failure(
    _event: &mut HookEvent,
    _ports: &impl StopPorts,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::StopFailure))
}

pub async fn resume_provider_failure(
    _attempt: RecoveryAttempt,
    _ports: &impl StopPorts,
) -> Result<(), HandlerError> {
    Err(unavailable(HookEventType::StopFailure))
}

#[cfg(test)]
#[path = "stop/tests.rs"]
mod tests;
