//! The Sessions handoff reads, ported from Python's `get_handoff` in
//! `mcp_proxy/tools/sessions/_handoff.py`.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::handoff_reconcile::{is_legacy_enter_failure, reconcile_late_compact};
use crate::handoff_records::agent_end_handoff;
use crate::handoff_state::{
    self, FAILED, GATE, NOT_DELIVERABLE, PENDING, TURN_END, Variables, names_attempt,
    retire_legacy_clear_handoff, text,
};
use crate::refs::python_uuid;

const ATTENTION_REASON: &str = "handoff_delivery_failed";

#[derive(Default)]
pub struct HandoffRead<'a> {
    pub agent_run_id: Option<&'a str>,
    pub failed_attempt_id: Option<&'a str>,
    pub reconcile_late_compact: bool,
}

/// Clears the matching attention entry after a committed late delivery.
pub trait CompactFailureAttention: Send + Sync {
    fn clear<'a>(
        &'a self,
        session_id: Uuid,
        reason: &'a str,
    ) -> BoxFut<'a, Result<(), DomainError>>;
}

/// Consumes the caller's pending compact handoff, or reads the one the selection names. The
/// answer is Python's tool result, refusals included.
pub async fn get_handoff(
    pool: &Pool,
    caller: Option<Uuid>,
    selection: HandoffRead<'_>,
    attention: Option<&dyn CompactFailureAttention>,
) -> Result<Value, DomainError> {
    let Some(session_id) = caller else {
        return Ok(json!({"success": false, "error": "No session context available"}));
    };
    let invalid = |error: &str| {
        Ok(json!({"success": false, "error": error, "error_code": "invalid_selector"}))
    };
    match (selection.agent_run_id, selection.failed_attempt_id) {
        (Some(_), Some(_)) => invalid("Select one handoff"),
        (_, None) if selection.reconcile_late_compact => invalid("Select a failed attempt"),
        (None, Some(attempt_id)) => {
            let found = if selection.reconcile_late_compact {
                late_delivery(pool, session_id, attempt_id, attention).await?
            } else {
                handoff_state::recover_failed(pool, session_id, attempt_id)
                    .await
                    .map_err(DomainError::internal)?
                    .map(|markdown| {
                        json!({
                            "success": true,
                            "found": true,
                            "session_id": session_id,
                            "attempt_id": attempt_id,
                            "delivery_state": NOT_DELIVERABLE,
                            "handoff": markdown,
                        })
                    })
            };
            Ok(found.unwrap_or_else(|| {
                json!({
                    "success": true,
                    "found": false,
                    "session_id": session_id,
                    "attempt_id": attempt_id,
                    "handoff": "",
                })
            }))
        }
        (Some(run), None) => agent_end(pool, session_id, run).await,
        (None, None) => pending(pool, session_id, attention).await,
    }
}

/// Delivers a failed attempt whose provider boundary landed late.
async fn late_delivery(
    pool: &Pool,
    session_id: Uuid,
    attempt_id: &str,
    attention: Option<&dyn CompactFailureAttention>,
) -> Result<Option<Value>, DomainError> {
    let Some(delivered) = reconcile_late_compact(pool, session_id, attempt_id).await? else {
        return Ok(None);
    };
    if let Some(attention) = attention
        && let Err(error) = attention.clear(session_id, ATTENTION_REASON).await
    {
        // The handoff is delivered, and the entry only asks for a look at the seat.
        tracing::warn!(%session_id, %error, "compact delivery attention was not cleared");
    }
    Ok(Some(json!({
        "success": true,
        "found": true,
        "session_id": session_id,
        "attempt_id": attempt_id,
        "delivery_state": "reconciled_late_compact",
        "handoff": delivered.markdown,
        "found_work": delivered.found_work,
        "found_work_gate_armed": delivered.gate_armed,
    })))
}

/// A child run's final handoff, which only the run's stored parent reads.
async fn agent_end(pool: &Pool, session_id: Uuid, run: &str) -> Result<Value, DomainError> {
    let missing = || {
        json!({
            "success": false,
            "error": format!("Agent run {run} not found"),
            "error_code": "run_not_found",
        })
    };
    let Some(run_id) = python_uuid(run) else {
        return Ok(missing());
    };
    let parent = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_opt(
                "SELECT parent_session_id FROM agent_runs WHERE id = $1",
                &[&run_id],
            )
            .await
        })
        .await
        .map_err(DomainError::internal)?;
    let Some(parent) = parent else {
        return Ok(missing());
    };
    if parent.get::<_, Option<Uuid>>(0) != Some(session_id) {
        return Ok(json!({
            "success": false,
            "error": "Agent handoff is available only to the parent session",
            "error_code": "access_denied",
        }));
    }
    let handoff = agent_end_handoff(pool, run_id)
        .await
        .map_err(DomainError::internal)?;
    Ok(json!({
        "success": true,
        "found": handoff.is_some(),
        "handoff_id": handoff.as_ref().map(|handoff| handoff.id),
        "agent_run_id": run,
        "session_id": handoff.as_ref().map(|handoff| handoff.session_id),
        "boundary_kind": "agent_end",
        "handoff": handoff.map_or_else(String::new, |handoff| handoff.markdown),
    }))
}

/// The no-argument read of the caller's own compact.
async fn pending(
    pool: &Pool,
    session_id: Uuid,
    attention: Option<&dyn CompactFailureAttention>,
) -> Result<Value, DomainError> {
    retire_legacy_clear_handoff(pool, session_id).await?;
    let (variables, source) = markers(pool, session_id).await?;
    if let Some((gate, attempt_id)) = failed_gate(&variables) {
        let legacy = is_legacy_enter_failure(gate, &source);
        let unconfirmed = legacy || text(Some(gate), "error_code") == Some("compact_unconfirmed");
        if unconfirmed
            && let Some(delivered) = late_delivery(pool, session_id, attempt_id, attention).await?
        {
            return Ok(delivered);
        }
        let field = |name: &str, legacy_text: &str| match legacy {
            true => json!(legacy_text),
            false => json!(gate.get(name)),
        };
        return Ok(json!({
            "success": true,
            "found": false,
            "session_id": session_id,
            "attempt_id": attempt_id,
            "delivery_failed": true,
            "delivery_abandoned": gate.get("delivery_abandoned") == Some(&Value::Bool(true)),
            "delivery_state": NOT_DELIVERABLE,
            "delivery_unconfirmed": unconfirmed,
            "error_code": field("error_code", "compact_unconfirmed"),
            "reason": gate.get("reason"),
            "retry_guidance": field(
                "retry_guidance",
                "Do not stage another compact while this Enter write is unconfirmed.",
            ),
            "recovery_guidance": field(
                "recovery_guidance",
                "Call get_handoff again after Codex records a matching compact boundary; \
                 failed_attempt_id reads the authored handoff without consuming it.",
            ),
            "handoff": "",
        }));
    }
    if variables.get(TURN_END) == Some(&Value::Bool(true))
        && variables.get(PENDING).is_some_and(Value::is_object)
    {
        return Ok(json!({
            "success": true,
            "found": false,
            "delivery_pending": true,
            "session_id": session_id,
            "handoff": "",
            "message": "set_handoff delivery is in flight; end the turn and call get_handoff \
                        after the continuation prompt",
        }));
    }
    Ok(match handoff_state::consume(pool, session_id).await? {
        None => json!({"success": true, "found": false, "session_id": null, "handoff": ""}),
        Some(delivered) => json!({
            "success": true,
            "found": true,
            "session_id": session_id,
            "handoff": delivered.markdown,
            "found_work": delivered.found_work,
            "found_work_gate_armed": delivered.gate_armed,
        }),
    })
}

/// The session's stored variables and its source, read without locks.
pub(crate) async fn markers(
    pool: &Pool,
    session_id: Uuid,
) -> Result<(Variables, String), DomainError> {
    let row = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_opt(
                "SELECT v.variables, s.source FROM sessions s
                 LEFT JOIN session_variables v ON v.session_id = s.id WHERE s.id = $1",
                &[&session_id],
            )
            .await
        })
        .await
        .map_err(DomainError::internal)?;
    Ok(match row {
        None => Default::default(),
        Some(row) => {
            let variables = match row.get(0) {
                Some(Value::Object(variables)) => variables,
                _ => Variables::new(),
            };
            (variables, row.get(1))
        }
    })
}

/// The gate of a failed or abandoned delivery whose attempt is still the failed one, with no
/// newer attempt pending.
fn failed_gate(variables: &Variables) -> Option<(&Value, &str)> {
    let gate = variables.get(GATE)?;
    let attempt_id = text(Some(gate), "attempt_id")?;
    let ended = ["delivery_failed", "delivery_abandoned"]
        .iter()
        .any(|name| gate.get(name) == Some(&Value::Bool(true)));
    let current =
        names_attempt(variables.get(FAILED), attempt_id) && !variables.contains_key(PENDING);
    (ended && current).then_some((gate, attempt_id))
}
