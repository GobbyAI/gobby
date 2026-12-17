//! Admission of an already resolved session from trusted caller observations.

use uuid::Uuid;

pub struct ResumeTarget<'a> {
    pub session_id: &'a str,
    pub project_id: Uuid,
    pub provider: &'a str,
    pub session_status: &'a str,
    pub provider_thread: Option<&'a str>,
    pub stored_definition: Option<&'a str>,
    /// The caller observed a live pane in the current terminal host epoch.
    pub live_pane: bool,
    /// Status of the run linked to this session, when present.
    pub linked_run_status: Option<&'a str>,
}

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
pub fn admit_resume_target<'a>(
    _project_id: Option<Uuid>,
    _target: Option<&ResumeTarget<'a>>,
    _requested_provider: Option<&str>,
    _destination: Option<ResumeDefinition<'_>>,
) -> Result<&'a str, ResumeRefusal> {
    Err(ResumeRefusal::MissingContext)
}
