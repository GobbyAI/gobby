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
