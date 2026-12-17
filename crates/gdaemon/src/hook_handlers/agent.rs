use gobby_agents::turn::TurnEvidence;
use gobby_core::route_family::BoxFut;
use gobby_ingress::{handlers::agent::skill_hint::SkillHintSource, seams::HandlerError};
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, TurnDisposition};
use uuid::Uuid;

use super::unavailable;
use crate::hook_deferred_activation::AgentInstructions;

pub struct AgentPorts<'a> {
    pub session: Option<&'a SessionRow>,
    pub project: Option<Uuid>,
    pub session_effects: &'a dyn AgentSessionEffects,
    pub host: &'a dyn AgentHostEffects,
    pub turns: &'a dyn AgentTurns,
    pub prompts: &'a dyn AgentPrompts,
    pub skills: Option<&'a dyn SkillHintSource>,
    pub instructions: Option<&'a dyn AgentInstructions>,
    pub debug_echo_enabled: bool,
    pub shutting_down: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentAdjustment {
    Increment,
    Decrement,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSessionAction<'a> {
    ComposerSubmitted,
    RecordPromptMetadata {
        prompt: &'a str,
        effort: Option<&'a str>,
    },
    ObserveModel(&'a str),
    BindTaskTurn,
    ResetSubagents,
    ClearBackgroundWaits,
    EnsureNativeSubagent,
    AdjustSubagents(SubagentAdjustment),
}

pub trait AgentSessionEffects: Send + Sync {
    fn apply<'a>(
        &'a self,
        session: &'a SessionRow,
        event: &'a HookEvent,
        action: AgentSessionAction<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

pub trait AgentHostEffects: Send + Sync {
    fn report_attention<'a>(&'a self, event: &'a HookEvent)
    -> BoxFut<'a, Result<(), HandlerError>>;
    fn mirror_completed_turn<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
    fn dispatch_summary<'a>(
        &'a self,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

pub trait AgentTurns: Send + Sync {
    fn begin(&self, session: Uuid, evidence: TurnEvidence) -> BoxFut<'_, Result<(), HandlerError>>;
    fn end(
        &self,
        session: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<(), HandlerError>>;
}

pub trait AgentPrompts: Send + Sync {
    fn help<'a>(
        &'a self,
        event: &'a HookEvent,
        project: Option<Uuid>,
        session: Option<&'a SessionRow>,
        prefix: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>>;

    fn intercept_skill<'a>(
        &'a self,
        event: &'a HookEvent,
        project: Option<Uuid>,
        session: Option<&'a SessionRow>,
        prompt: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>>;
}

pub async fn before_agent(
    _event: &mut HookEvent,
    _ports: &AgentPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::BeforeAgent))
}

pub async fn after_agent(
    _event: &mut HookEvent,
    _ports: &AgentPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::AfterAgent))
}

pub async fn subagent_start(
    _event: &mut HookEvent,
    _ports: &AgentPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::SubagentStart))
}

pub async fn subagent_stop(
    _event: &mut HookEvent,
    _ports: &AgentPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::SubagentStop))
}

#[cfg(test)]
#[path = "agent/tests.rs"]
mod tests;
