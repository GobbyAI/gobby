//! Admission of an already resolved session from trusted caller observations.

use uuid::Uuid;

use crate::spawn_provider::normalize_optional_model;

/// Observations for the session resolved in the admitted project.
pub struct ResumeTarget<'a> {
    pub session_id: &'a str,
    pub project_id: Uuid,
    pub provider: &'a str,
    pub session_status: &'a str,
    pub provider_thread: Option<&'a str>,
    pub stored_definition: Option<&'a str>,
    /// A pending or live pane matches the host epoch. If the epoch is unknown,
    /// any pending or live pane linked to this session counts.
    pub live_pane: bool,
    /// Status of the run linked to this session, when present.
    pub linked_run_status: Option<&'a str>,
}

/// The resolved destination definition and its authorization facts.
pub struct ResumeDefinition<'a> {
    pub name: &'a str,
    pub enabled: bool,
    pub accepts_retype: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResumeRefusal {
    MissingContext,
    MissingTarget,
    WrongProject,
    UnsupportedProvider,
    ProviderMismatch,
    SessionLive,
    AgentRunLive,
    Deleted,
    MissingProviderThread,
    DefinitionMismatch,
}

/// Admit a resume using the concrete provider override and resolved destination definition.
///
/// The caller propagates observation errors and binds a successful decision to
/// the launch claim. This snapshot check acquires no claim of its own.
pub fn admit_resume_target<'a>(
    project_id: Option<Uuid>,
    target: Option<&ResumeTarget<'a>>,
    requested_provider: Option<&str>,
    destination: Option<ResumeDefinition<'_>>,
) -> Result<&'a str, ResumeRefusal> {
    let project_id = project_id.ok_or(ResumeRefusal::MissingContext)?;
    let target = target.ok_or(ResumeRefusal::MissingTarget)?;
    if target.project_id != project_id {
        return Err(ResumeRefusal::WrongProject);
    }
    if !matches!(
        target.provider,
        "agy" | "claude" | "codex" | "droid" | "grok"
    ) {
        return Err(ResumeRefusal::UnsupportedProvider);
    }
    if requested_provider
        .is_some_and(|provider| !provider.is_empty() && provider != target.provider)
    {
        return Err(ResumeRefusal::ProviderMismatch);
    }

    let run_live = matches!(
        target.linked_run_status,
        Some("queued" | "pending" | "running")
    );
    let session_live = match target.session_status {
        "paused" | "idle" | "waiting" => target.live_pane || run_live,
        "active" | "interrupted" | "awaiting_input" | "awaiting_approval" | "awaiting_handoff" => {
            true
        }
        _ => false,
    };
    if session_live {
        return Err(ResumeRefusal::SessionLive);
    }
    if run_live {
        return Err(ResumeRefusal::AgentRunLive);
    }
    if target.session_status == "deleted" {
        return Err(ResumeRefusal::Deleted);
    }

    let thread = target
        .provider_thread
        .filter(|thread| {
            !thread.is_empty()
                && !thread.starts_with("agent-")
                && (*thread != target.session_id || target.provider == "claude")
        })
        .ok_or(ResumeRefusal::MissingProviderThread)?;

    let stored_definition = target
        .stored_definition
        .filter(|name| !name.is_empty())
        .unwrap_or("default");
    let (definition_name, can_retype) = destination.map_or(("default", false), |definition| {
        (
            definition.name,
            definition.enabled && definition.accepts_retype,
        )
    });
    if definition_name != stored_definition && !can_retype {
        return Err(ResumeRefusal::DefinitionMismatch);
    }
    Ok(thread)
}

/// The resumed seat's provider and the inputs to launch model resolution.
#[derive(Debug, PartialEq, Eq)]
pub struct ResumeLaunchDefaults<'a> {
    pub provider: &'a str,
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
}

/// Select launch defaults for an already-admitted seat.
pub fn resume_launch_defaults<'a>(
    provider: &'a str,
    saved_model: Option<&'a str>,
    saved_reasoning_effort: Option<&'a str>,
    requested_model: Option<&'a str>,
    requested_reasoning_effort: Option<&'a str>,
) -> ResumeLaunchDefaults<'a> {
    ResumeLaunchDefaults {
        provider,
        model: normalize_optional_model(requested_model)
            .or_else(|| normalize_optional_model(saved_model)),
        reasoning_effort: requested_reasoning_effort
            .filter(|effort| !effort.is_empty())
            .or(saved_reasoning_effort),
    }
}
