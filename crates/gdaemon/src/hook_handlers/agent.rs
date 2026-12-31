use chrono::{DateTime, Utc};
use gobby_agents::turn::{KeylessBeginReplay, TurnEvidence, TurnTransition};
use gobby_core::route_family::BoxFut;
use gobby_ingress::envelope::Envelope;
use gobby_ingress::handlers::agent::skill_hint::{
    InstalledSkillTriggers, SkillHintSource, add_skill_prompt_hint,
};
use gobby_ingress::handlers::responses::apply_debug_echo;
use gobby_ingress::handlers::turns::project_turn_evidence;
use gobby_ingress::seams::HandlerError;
use gobby_runtime::pystr::{isspace, strip};
use gobby_sessions::{model::SessionRow, transcripts::parser::observed_reasoning_effort};
use gobby_workflows::event::{
    HookDecision, HookEvent, HookResponse, SessionSource, TurnDisposition,
};
use serde_json::Value;
use uuid::Uuid;

use crate::hook_deferred_activation::AgentInstructions;

use super::continuation_delivery::NativePromptPublisher;

/// Capabilities supplied after ingress verifies the event's session and project.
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
    /// Resolve a reported alias and persist the canonical model for the admitted row.
    ObserveModel(&'a str),
    BindTaskTurn,
    ResetSubagents,
    ClearBackgroundWaits,
    EnsureNativeSubagent,
    /// Adjust the owner's counter atomically, clamping at zero and deriving its active flag.
    AdjustSubagents(SubagentAdjustment),
}

impl AgentSessionAction<'_> {
    fn operation(self) -> &'static str {
        match self {
            Self::ComposerSubmitted => "record composer submission",
            Self::RecordPromptMetadata { .. } => "persist prompt metadata",
            Self::ObserveModel(_) => "record reported model",
            Self::BindTaskTurn => "bind task turn",
            Self::ResetSubagents => "reset subagent state",
            Self::ClearBackgroundWaits => "clear background waits",
            Self::EnsureNativeSubagent => "count inherited native subagent",
            Self::AdjustSubagents(SubagentAdjustment::Increment) => "increment subagent count",
            Self::AdjustSubagents(SubagentAdjustment::Decrement) => "decrement subagent count",
        }
    }
}

pub trait AgentSessionEffects: Send + Sync {
    fn apply<'a>(
        &'a self,
        session: &'a SessionRow,
        event: &'a HookEvent,
        action: AgentSessionAction<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// Scope event-based operations to the composer-admitted owner.
/// An event payload cannot supply the owner of attention or transcript state.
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
    fn begin(
        &self,
        session: Uuid,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<Option<TurnTransition>, HandlerError>>;
    /// Check replay freshness atomically with begin. A port without that capability refuses.
    fn begin_replay(
        &self,
        _session: Uuid,
        _evidence: TurnEvidence,
        _replay: KeylessBeginReplay,
    ) -> BoxFut<'_, Result<Option<TurnTransition>, HandlerError>> {
        Box::pin(async {
            Err(HandlerError::SeamUnavailable {
                message: "detached turn begin is unavailable".into(),
            })
        })
    }
    fn end(
        &self,
        session: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<(), HandlerError>>;
}

/// Render prompt context from verified scope. Without a session, these methods
/// are read-only and use the supplied project or global scope.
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

pub(crate) trait PromptReceiptPublisher: Send + Sync {
    fn publish<'a>(
        &'a self,
        session: &'a SessionRow,
        prompt: &'a str,
        occurred_at: DateTime<Utc>,
        generation: i64,
    ) -> BoxFut<'a, ()>;
}

/// The hook caller supplies occurrence evidence from the admitted envelope.
/// A normalized event timestamp can fall back to receipt time and is insufficient.
pub struct AdmittedPromptReceipt<'a> {
    publisher: &'a dyn PromptReceiptPublisher,
    occurred_at: DateTime<Utc>,
}

impl<'a> AdmittedPromptReceipt<'a> {
    /// Use the original socket-admitted envelope for this publisher's CLI caller.
    pub fn from_envelope(
        publisher: &'a NativePromptPublisher<'_>,
        envelope: &Envelope,
    ) -> Option<Self> {
        let occurred_at = admitted_occurrence(envelope.enqueued_at.as_deref())?;
        Some(Self::from_admitted_occurrence(publisher, occurred_at))
    }

    pub(crate) fn from_admitted_occurrence(
        publisher: &'a NativePromptPublisher<'_>,
        occurred_at: DateTime<Utc>,
    ) -> Self {
        Self {
            publisher,
            occurred_at,
        }
    }
}

fn admitted_occurrence(enqueued_at: Option<&str>) -> Option<DateTime<Utc>> {
    let occurred_at = DateTime::parse_from_rfc3339(enqueued_at?).ok()?.to_utc();
    (occurred_at <= Utc::now()).then_some(occurred_at)
}

pub async fn before_agent(
    event: &mut HookEvent,
    ports: &AgentPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    before_agent_with_receipts(event, ports, None).await
}

pub async fn before_agent_with_receipts(
    event: &mut HookEvent,
    ports: &AgentPorts<'_>,
    receipt: Option<AdmittedPromptReceipt<'_>>,
) -> Result<HookResponse, HandlerError> {
    Ok(before_agent_prompt(event, ports, receipt, None)
        .await?
        .unwrap_or_default())
}

/// A detached prompt that could not begin returns no response or begin effects.
pub(crate) async fn before_agent_replay(
    event: &mut HookEvent,
    ports: &AgentPorts<'_>,
    replay: KeylessBeginReplay,
) -> Result<Option<HookResponse>, HandlerError> {
    before_agent_prompt(event, ports, None, Some(replay)).await
}

async fn before_agent_prompt(
    event: &mut HookEvent,
    ports: &AgentPorts<'_>,
    receipt: Option<AdmittedPromptReceipt<'_>>,
    replay: Option<KeylessBeginReplay>,
) -> Result<Option<HookResponse>, HandlerError> {
    let prompt = event
        .data
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("");
    let trimmed = strip(prompt);
    if let Some(session) = ports.session
        && !prepare_admitted_prompt(event, ports, session, prompt, trimmed, receipt, replay).await?
    {
        return Ok(None);
    }

    if is_help_prompt(trimmed) {
        let prefix = if event.source == SessionSource::Codex {
            "$gobby"
        } else {
            "/gobby"
        };
        let content = best_effort(
            event,
            "render help",
            ports.prompts.help(event, ports.project, ports.session, prefix).await,
        )
        .unwrap_or_else(|| {
            "Display this help immediately and finish. Make zero tool calls.\n\nGobby help is unavailable."
                .into()
        });
        if event.source == SessionSource::Grok {
            if let Some(session) = ports.session {
                finish_turn(event, ports, session, TurnDisposition::Completed).await;
            }
            let reason = content
                .split_once("\n\n")
                .map(|(_, body)| body)
                .filter(|body| !body.is_empty())
                .unwrap_or(&content);
            return Ok(Some(HookResponse {
                decision: HookDecision::Block,
                reason: Some(reason.into()),
                ..HookResponse::default()
            }));
        }
        return Ok(Some(HookResponse {
            context: Some(content),
            ..HookResponse::default()
        }));
    }

    let mut response = HookResponse::default();
    if let Some(skills) = ports.skills
        && !trimmed.is_empty()
    {
        match ports
            .prompts
            .intercept_skill(event, ports.project, ports.session, trimmed)
            .await
        {
            Ok(Some(content)) if !content.is_empty() => {
                response.add_context([("skill_command".into(), content)], false);
            }
            Ok(_) => {
                add_skill_prompt_hint(
                    &RedactedSkillHints(skills),
                    ports.project,
                    trimmed,
                    false,
                    &mut response,
                )
                .await;
            }
            Err(_) => warn_effect(event, "intercept skill"),
        }
    }
    if let Some((session, instructions)) = ports.session.zip(ports.instructions) {
        let _ = best_effort(
            event,
            "inject agent instructions",
            instructions.inject(event, session, &mut response).await,
        );
    }
    apply_debug_echo(event.event_type, ports.debug_echo_enabled, &mut response);
    Ok(Some(response))
}

pub async fn after_agent(
    event: &mut HookEvent,
    ports: &AgentPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    let mut response = HookResponse::default();
    if let Some(session) = ports.session {
        let _ = best_effort(
            event,
            "report attention",
            ports.host.report_attention(event).await,
        );
        let disposition = event.lifecycle.turn_disposition;
        if disposition == TurnDisposition::Completed && !native_subagent(event) {
            let _ = best_effort(
                event,
                "mirror completed turn",
                ports.host.mirror_completed_turn(event).await,
            );
        }
        if disposition != TurnDisposition::Unknown && !ports.shutting_down {
            finish_turn(event, ports, session, disposition).await;
        }
    }
    apply_debug_echo(event.event_type, ports.debug_echo_enabled, &mut response);
    Ok(response)
}

pub async fn subagent_start(
    event: &mut HookEvent,
    ports: &AgentPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    adjust_subagents(event, ports, SubagentAdjustment::Increment).await;
    Ok(HookResponse::default())
}

pub async fn subagent_stop(
    event: &mut HookEvent,
    ports: &AgentPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    adjust_subagents(event, ports, SubagentAdjustment::Decrement).await;
    Ok(HookResponse::default())
}

async fn prepare_admitted_prompt(
    event: &HookEvent,
    ports: &AgentPorts<'_>,
    session: &SessionRow,
    prompt: &str,
    trimmed: &str,
    receipt: Option<AdmittedPromptReceipt<'_>>,
    replay: Option<KeylessBeginReplay>,
) -> Result<bool, HandlerError> {
    let closes_session =
        trimmed.eq_ignore_ascii_case("/clear") || trimmed.eq_ignore_ascii_case("/exit");
    let replay_transition = if let Some(replay) = replay
        && event.lifecycle.provider_turn_key.is_none()
        && !closes_session
        && !ports.shutting_down
    {
        let Some(evidence) =
            best_effort(event, "project turn evidence", project_turn_evidence(event))
        else {
            return Ok(false);
        };
        let transition = ports
            .turns
            .begin_replay(session.id, evidence, replay)
            .await?;
        if !transition.as_ref().is_some_and(|turn| turn.applied) {
            return Ok(false);
        }
        transition
    } else {
        None
    };
    let _ = best_effort(
        event,
        "report attention",
        ports.host.report_attention(event).await,
    );
    if native_subagent(event) {
        if event.source == SessionSource::Grok {
            session_effect(
                event,
                ports,
                session,
                AgentSessionAction::EnsureNativeSubagent,
            )
            .await;
        }
    } else {
        use AgentSessionAction::*;

        session_effect(event, ports, session, ComposerSubmitted).await;
        if let Some(effort) = observed_reasoning_effort(&event.data) {
            session_effect(
                event,
                ports,
                session,
                RecordPromptMetadata {
                    prompt,
                    effort: Some(&effort),
                },
            )
            .await;
        }
        if let Some(model) = event
            .data
            .get("model")
            .and_then(Value::as_str)
            .map(strip)
            .filter(|model| !model.is_empty())
        {
            session_effect(event, ports, session, ObserveModel(model)).await;
        }
        for action in [BindTaskTurn, ResetSubagents, ClearBackgroundWaits] {
            session_effect(event, ports, session, action).await;
        }
    }

    if closes_session {
        let _ = best_effort(
            event,
            "dispatch session summary",
            ports.host.dispatch_summary(session).await,
        );
        return Ok(true);
    }
    let transition = if replay_transition.is_some() {
        replay_transition
    } else if !ports.shutting_down
        && let Some(evidence) =
            best_effort(event, "project turn evidence", project_turn_evidence(event))
    {
        best_effort(
            event,
            "begin turn",
            ports.turns.begin(session.id, evidence).await,
        )
        .flatten()
    } else {
        None
    };
    if let Some(receipt) = receipt
        && let Some(generation) = transition.and_then(|turn| receipt_generation(turn, session.id))
    {
        receipt
            .publisher
            .publish(session, prompt, receipt.occurred_at, generation)
            .await;
    }
    Ok(true)
}

fn receipt_generation(turn: TurnTransition, session: Uuid) -> Option<i64> {
    (turn.applied && turn.session_id == session).then_some(turn.generation)
}

async fn finish_turn(
    event: &HookEvent,
    ports: &AgentPorts<'_>,
    session: &SessionRow,
    disposition: TurnDisposition,
) {
    if let Some(evidence) =
        best_effort(event, "project turn evidence", project_turn_evidence(event))
    {
        let _ = best_effort(
            event,
            "finish turn",
            ports.turns.end(session.id, disposition, evidence).await,
        );
    }
}

async fn adjust_subagents(
    event: &HookEvent,
    ports: &AgentPorts<'_>,
    adjustment: SubagentAdjustment,
) {
    if let Some(session) = ports.session {
        session_effect(
            event,
            ports,
            session,
            AgentSessionAction::AdjustSubagents(adjustment),
        )
        .await;
    }
}

async fn session_effect(
    event: &HookEvent,
    ports: &AgentPorts<'_>,
    session: &SessionRow,
    action: AgentSessionAction<'_>,
) {
    let _ = best_effort(
        event,
        action.operation(),
        ports.session_effects.apply(session, event, action).await,
    );
}

fn native_subagent(event: &HookEvent) -> bool {
    // Ingress clears this metadata before setting the verified native-child binding.
    event.metadata.get("_native_subagent_binding") == Some(&Value::Bool(true))
}

pub(crate) fn is_help_prompt(prompt: &str) -> bool {
    let mut words = prompt.split(isspace).filter(|word| !word.is_empty());
    words.next().is_some_and(|prefix| {
        prefix.eq_ignore_ascii_case("/gobby") || prefix.eq_ignore_ascii_case("$gobby")
    }) && words
        .next()
        .is_none_or(|word| word.eq_ignore_ascii_case("help"))
        && words.next().is_none()
}

fn best_effort<T, E>(
    event: &HookEvent,
    operation: &'static str,
    result: Result<T, E>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(_) => {
            warn_effect(event, operation);
            None
        }
    }
}

fn warn_effect(event: &HookEvent, operation: &'static str) {
    // Port errors can contain payload text. Log only the operation and event kind.
    tracing::warn!(
        hook = event.event_type.as_str(),
        operation,
        "Agent hook effect failed"
    );
}

// The shared hint helper logs errors while preserving its fallback behavior.
struct RedactedSkillHints<'a>(&'a dyn SkillHintSource);

impl SkillHintSource for RedactedSkillHints<'_> {
    fn installed_skills(
        &self,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<InstalledSkillTriggers>, HandlerError>> {
        Box::pin(async move {
            self.0
                .installed_skills(project)
                .await
                .map_err(|_| HandlerError::Handler {
                    message: "skill catalog lookup failed".into(),
                })
        })
    }

    fn render_hint<'a>(
        &'a self,
        project: Option<Uuid>,
        skill_name: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>> {
        Box::pin(async move {
            self.0
                .render_hint(project, skill_name)
                .await
                .map_err(|_| HandlerError::Handler {
                    message: "skill hint rendering failed".into(),
                })
        })
    }
}

#[cfg(test)]
#[path = "agent/tests.rs"]
mod tests;
