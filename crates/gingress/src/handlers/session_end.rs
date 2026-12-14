//! Session-end lifecycle planning, after ingress admission.

use crate::adapters::hook_types::SessionEndReason;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEndStatus {
    AwaitingHandoff,
    Idle,
    Paused,
    Interrupted,
    Expired,
}

impl SessionEndStatus {
    pub fn is_terminal_outcome(self) -> bool {
        self == Self::Expired
    }
}

/// Classify the requested lifecycle outcome. The caller owns admission,
/// live-session checks and the actual conditional status transition.
pub fn classify_end_status(
    reason: SessionEndReason,
    session_type: Option<&str>,
    previous_status: Option<&str>,
) -> SessionEndStatus {
    match reason {
        SessionEndReason::Compact => SessionEndStatus::AwaitingHandoff,
        SessionEndReason::Idle if session_type == Some("web_chat") => match previous_status {
            Some("paused") => SessionEndStatus::Paused,
            Some("interrupted") => SessionEndStatus::Interrupted,
            _ => SessionEndStatus::Idle,
        },
        _ => SessionEndStatus::Expired,
    }
}

/// Local lifecycle port diagnostic. Service-specific errors stay at the binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LifecycleError {
    /// The local port is unavailable; for terminal lifecycle requests this is deferred.
    Unavailable,
}

/// Resolved session metadata for the deferred auto-link job.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionEndAutoLinkJob {
    pub session_id: String,
    pub project_id: String,
    pub machine_id: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub cwd: Option<std::path::PathBuf>,
}

/// Submission only; the eventual worker owns job execution.
pub trait SessionEndAutoLink {
    fn submit_session_end_auto_link(
        &self,
        job: SessionEndAutoLinkJob,
    ) -> Result<(), LifecycleError>;
}

/// Distinguishes unavailable prerequisites from acceptance and submission failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AutoLinkOutcome {
    Skipped,
    Accepted,
    Failed(LifecycleError),
}

/// Enqueue a resolved job if both the port and job are present.
pub fn enqueue_auto_link(
    port: Option<&dyn SessionEndAutoLink>,
    job: Option<SessionEndAutoLinkJob>,
) -> AutoLinkOutcome {
    match (port, job) {
        (Some(port), Some(job)) => match port.submit_session_end_auto_link(job) {
            Ok(()) => AutoLinkOutcome::Accepted,
            Err(error) => AutoLinkOutcome::Failed(error),
        },
        _ => AutoLinkOutcome::Skipped,
    }
}

/// Provisional local AG-2 contract; confirm with the owning service before binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalAction<'a> {
    Complete,
    Fail { reason: &'a str },
}

/// Already-resolved metadata for the local contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentRunTerminationRequest<'a> {
    pub run_id: &'a str,
    pub session_id: &'a str,
    pub action: TerminalAction<'a>,
    pub result: Option<&'a str>,
    pub tool_calls_count: u64,
    pub turns_used: u64,
}

/// Terminal lifecycle outcome reported by the eventual owner, not inferred by ingress.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunTerminalOutcome {
    Terminated { persisted_status: String },
    AlreadyTerminal { status: String },
    OwnedByTerminator,
    NotFound,
}

/// Provisional async port shape only. No service is bound here.
pub trait AgentRunTermination {
    fn terminate(
        &self,
        request: AgentRunTerminationRequest<'_>,
    ) -> impl std::future::Future<Output = Result<RunTerminalOutcome, LifecycleError>> + Send;
}
