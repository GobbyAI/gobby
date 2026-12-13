//! The completion hand-off: a run's terminal transition passed to the one deliverer.
//!
//! The deliverer keeps each hand-off until the subscriber acknowledges it and reconciles an
//! uncertain reply itself, so a caller hands off once and never retries.

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// The structured exit result, as `build_agent_exit_notification` in
/// `src/gobby/agents/run_completion.py` composes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedResult {
    pub status: String,
    pub run_id: Uuid,
    /// `None` is Python's `dirty_paths=None`; an empty list is a clean run.
    pub dirty_paths: Option<Vec<String>>,
    pub terminal_reason: Option<String>,
    pub incomplete_step: Option<String>,
    pub remediation: Option<String>,
    pub signoff_message: Option<String>,
    /// The stored error, when another writer ended the run first and not as a success.
    pub error: Option<String>,
}

/// What the ending agent's session and worktree say about its exit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExitFacts<'a> {
    pub blocker_handed_off: bool,
    pub early_exit_step: Option<&'a str>,
    /// `None` when the paths could not be read; an empty list is a clean run.
    pub dirty_paths: Option<&'a [String]>,
    pub signoff: Option<&'a str>,
}

/// The result and message for a run's waiters.
pub fn compose_exit(run_id: Uuid, _exit: &ExitFacts<'_>) -> (ComposedResult, String) {
    let result = ComposedResult {
        status: "success".to_owned(),
        run_id,
        dirty_paths: None,
        terminal_reason: None,
        incomplete_step: None,
        remediation: None,
        signoff_message: None,
        error: None,
    };
    (result, String::new())
}

/// One terminal transition to deliver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionHandoff {
    /// Re-read the committed run and deliver it, as `deliver_existing_terminal_run`.
    Existing {
        run_id: Uuid,
        message: Option<String>,
    },
    /// Deliver a composed result, as `deliver_and_cleanup_terminal_run`.
    Composed {
        run_id: Uuid,
        result: Option<ComposedResult>,
        message: String,
    },
}

/// Why a hand-off was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionRefusal {
    /// Delivery admission is closed while the daemon stops.
    AdmissionClosed,
}

/// The one deliverer of terminal transitions.
pub trait CompletionDelivery: Send + Sync {
    /// Accepts one hand-off. Acceptance is the caller's whole duty.
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>>;
}
