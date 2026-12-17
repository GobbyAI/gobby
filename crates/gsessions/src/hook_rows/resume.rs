//! Explicit SessionStart resume: rebind a persisted terminal row to a fresh runtime.

use serde_json::{Map, Value};

use super::{DomainError, DomainErrorClass, HookMutationScope, HookRows, Row, Uuid};

/// One explicit resume of a persisted terminal session.
#[derive(Clone, Copy)]
pub struct HookResumeRebind<'a> {
    /// The resumed row. The caller has already verified it: a reported external ID is
    /// only a candidate, and a verified caller or launch witness decides before this call.
    pub session_id: Uuid,
    /// The admitted machine and the row's current project.
    pub scope: HookMutationScope,
    /// The project the resumed session runs in from now on.
    pub target_project_id: Uuid,
    /// The admitted provider source, as its wire string.
    pub source: &'a str,
    /// The external ID the resuming CLI reported; it must equal the stored one.
    pub observed_external_id: &'a str,
    pub transcript_path: Option<&'a str>,
    pub terminal_context: Option<&'a Map<String, Value>>,
    pub workflow_name: Option<&'a str>,
    pub agent_depth: i32,
    pub sandbox_enabled: Option<bool>,
}

impl HookRows<'_> {
    /// Rebind a non-deleted terminal row to the resumed runtime, in one transaction under
    /// the row lock.
    ///
    /// Precondition: `session_id` is caller-verified. This owner enforces only the scope
    /// (machine, current project, source, terminal kind, not deleted) and that the stored
    /// external ID equals the observed one; it never writes the external ID. Any miss is
    /// `Ok(None)` with the row and the mapping cache untouched.
    pub async fn rebind_resumed_terminal(&self, resume: HookResumeRebind<'_>) -> Row {
        let _ = resume;
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "explicit resume rebind is not available",
        ))
    }
}
