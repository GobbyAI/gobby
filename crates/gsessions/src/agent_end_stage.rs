//! Stages the handoff an agent leaves when it ends its own run, ported from
//! `build_handoff_payload` and `stage_agent_end_handoff` in
//! `src/gobby/sessions/handoff_records.py`.

use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::handoff_records::HandoffPayload;

/// A validated agent-end handoff, ready to stage.
pub struct AgentEndPayload(HandoffPayload);

/// Validates the handoff fields in `arguments`, or returns Python's refusal text.
///
/// # Errors
///
/// Returns the text Python's `build_handoff_payload` raises for a malformed handoff.
pub fn build_agent_end_payload(arguments: &Map<String, Value>) -> Result<AgentEndPayload, String> {
    let _ = arguments;
    Err("not implemented".to_owned())
}

/// Stages `payload` as the agent-end handoff of `run_id`, written for its `child` session and
/// delivered to its `parent`, in the caller's transaction, which holds the run's row lock and
/// has checked that boundary. A retry gets the handoff staged first. Returns its id.
///
/// # Errors
///
/// Returns Python's text when the handoff cannot be stored or a staged one names another
/// child or parent.
pub async fn stage_agent_end_handoff(
    tx: &Transaction<'_>,
    run_id: Uuid,
    child: Uuid,
    parent: Uuid,
    payload: &AgentEndPayload,
) -> Result<Uuid, String> {
    let _ = (tx, run_id, child, parent, &payload.0);
    Err("not implemented".to_owned())
}
