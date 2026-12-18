//! Stages the handoff an agent leaves when it ends its own run, ported from
//! `build_handoff_payload` and `stage_agent_end_handoff` in
//! `src/gobby/sessions/handoff_records.py`.

use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::handoff_records::{HandoffPayload, insert_record};

/// The one public text for a handoff storage refused, which never carries the storage error.
const NOT_STORED: &str = "agent-end handoff could not be stored";

fn not_stored<E>(_: E) -> String {
    NOT_STORED.to_owned()
}

/// A validated agent-end handoff, ready to stage.
pub struct AgentEndPayload(HandoffPayload);

/// Validates the handoff fields in `arguments`, or returns Python's refusal text.
///
/// # Errors
///
/// Returns the text Python's `build_handoff_payload` raises for a malformed handoff.
pub fn build_agent_end_payload(arguments: &Map<String, Value>) -> Result<AgentEndPayload, String> {
    HandoffPayload::build(|key| arguments.get(key), Vec::new()).map(AgentEndPayload)
}

/// Stages `payload` as the agent-end handoff of `run_id`, written for its `child` session and
/// delivered to its `parent`, in the caller's transaction, which holds the run's row lock and
/// has checked that boundary. A retry gets the handoff staged first. Returns its id.
///
/// # Errors
///
/// Returns Python's text when a staged handoff names another child or parent, or its receipt
/// conflicts, and one fixed text when storage refuses the handoff. The caller rolls its
/// transaction back on an error.
pub async fn stage_agent_end_handoff(
    tx: &Transaction<'_>,
    run_id: Uuid,
    child: Uuid,
    parent: Uuid,
    payload: &AgentEndPayload,
) -> Result<Uuid, String> {
    let attempt_id = run_id.simple().to_string();
    let staged = tx
        .query_opt(
            "SELECT h.id, h.session_id, d.continuation_session_id
             FROM session_handoff_deliveries d JOIN session_handoffs h ON h.id = d.handoff_id
             WHERE d.attempt_id = $1 AND d.boundary_kind = 'agent_end' LIMIT 1",
            &[&attempt_id],
        )
        .await
        .map_err(not_stored)?;
    if let Some(row) = staged {
        let (id, session, continuation): (Uuid, Uuid, Option<Uuid>) =
            (row.get(0), row.get(1), row.get(2));
        if session != child || continuation != Some(parent) {
            return Err("agent-end handoff conflicts with the agent run boundary".to_owned());
        }
        return Ok(id);
    }
    let id = insert_record(tx, child, &payload.0)
        .await
        .map_err(not_stored)?;
    let inserted = tx
        .execute(
            "INSERT INTO session_handoff_deliveries (
                 handoff_id, attempt_id, boundary_kind, continuation_session_id)
             VALUES ($1, $2, 'agent_end', $3) ON CONFLICT DO NOTHING",
            &[&id, &attempt_id, &parent],
        )
        .await
        .map_err(not_stored)?;
    if inserted != 1 {
        return Err("handoff delivery receipt conflicts with the staged attempt".to_owned());
    }
    Ok(id)
}
