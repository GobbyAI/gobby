//! The completion hand-off: a run's terminal transition passed to the one deliverer.
//!
//! The deliverer keeps each hand-off until the subscriber acknowledges it and reconciles an
//! uncertain reply itself, so a caller hands off once and never retries.

use gobby_core::json::quote;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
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

impl ComposedResult {
    /// The JSON object Python's waiters get, where an unset optional field has no key.
    pub(crate) fn to_value(&self) -> Value {
        let mut value = json!({
            "status": self.status,
            "run_id": self.run_id.to_string(),
            "dirty_paths": self.dirty_paths,
        });
        for (key, text) in [
            ("terminal_reason", &self.terminal_reason),
            ("incomplete_step", &self.incomplete_step),
            ("remediation", &self.remediation),
            ("signoff_message", &self.signoff_message),
            ("error", &self.error),
        ] {
            if let Some(text) = text {
                value[key] = json!(text);
            }
        }
        value
    }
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

const DIRTY_PATH_REMEDIATION: &str =
    "Commit or revert attributed dirty paths before treating this run as complete.";

/// The result and message for a run's waiters. A handed-off blocker outranks an early exit,
/// which outranks dirty paths.
pub fn compose_exit(run_id: Uuid, exit: &ExitFacts<'_>) -> (ComposedResult, String) {
    let early_exit_step = exit
        .early_exit_step
        .filter(|step| !step.is_empty() && !exit.blocker_handed_off);
    let dirty = exit.dirty_paths.is_some_and(|paths| !paths.is_empty());
    let (status, terminal_reason) = if exit.blocker_handed_off {
        ("blocked", Some("task_blocker"))
    } else if early_exit_step.is_some() {
        ("incomplete", Some("early_exit"))
    } else if dirty {
        ("incomplete", None)
    } else {
        ("success", None)
    };
    let remediation = (dirty && terminal_reason.is_none()).then_some(DIRTY_PATH_REMEDIATION);
    let dirty_json = exit.dirty_paths.map_or_else(
        || "null".to_owned(),
        |paths| {
            let quoted: Vec<String> = paths.iter().map(|path| quote(path, true)).collect();
            format!("[{}]", quoted.join(","))
        },
    );
    let message = match remediation {
        Some(remediation) => format!(
            "Agent {run_id} left attributed dirty paths; {remediation} dirty_paths={dirty_json}"
        ),
        None => format!("Agent {run_id} completed; dirty_paths={dirty_json}"),
    };
    let result = ComposedResult {
        status: status.to_owned(),
        run_id,
        dirty_paths: exit.dirty_paths.map(<[String]>::to_vec),
        terminal_reason: terminal_reason.map(str::to_owned),
        incomplete_step: early_exit_step.map(str::to_owned),
        remediation: remediation.map(str::to_owned),
        signoff_message: exit
            .signoff
            .filter(|signoff| !signoff.is_empty())
            .map(str::to_owned),
        error: None,
    };
    (result, message)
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
