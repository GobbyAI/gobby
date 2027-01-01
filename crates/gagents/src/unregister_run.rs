//! The state-only cancellation used by the internal unregister tool.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_ref::python_uuid;
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::runs::{RunReadError, RunStatus};
use crate::termination::{RunEnding, store_ending};

/// Result of resolving the reference and applying the state transition, if needed.
pub enum Unregistered {
    Refused(Value),
    Changed(Uuid),
    Existing { run: Uuid, status: String },
}

/// Resolve an exact run ID or a unique prefix, then cancel a pending or running row.
///
/// The caller delivers the existing completion after commit and revokes managed credentials
/// for a transition it performed. No process signal is part of unregistering.
///
/// # Errors
///
/// Returns a storage error when the run lookup or fenced transition fails.
pub async fn unregister_run(
    pool: &Pool,
    sessions: StatusSink,
    reference: &str,
    held_terminals: &[Uuid],
) -> Result<Unregistered, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        let id = match resolve(tx, reference).await? {
            Ok(id) => id,
            Err(answer) => return Ok(Unregistered::Refused(answer)),
        };
        let Some(row) = tx
            .query_opt(
                "SELECT status, terminal_id FROM agent_runs WHERE id = $1 FOR UPDATE",
                &[&id],
            )
            .await?
        else {
            return Ok(Unregistered::Refused(missing(reference)));
        };
        let status: String = row.get(0);
        if !matches!(status.as_str(), "pending" | "running") {
            return Ok(Unregistered::Existing { run: id, status });
        }
        store_ending(
            tx,
            sessions,
            &RunEnding {
                run_id: id,
                terminal_id: row.get(1),
                status: RunStatus::Cancelled,
                error: None,
                result: None,
                terminal_reason: None,
                counters: None,
                sandbox_violations: None,
                held_terminals,
                composed: None,
            },
        )
        .await?;
        Ok(Unregistered::Changed(id))
    })
    .await
}

async fn resolve(
    tx: &Transaction<'_>,
    reference: &str,
) -> Result<Result<Uuid, Value>, RunReadError> {
    let prefix = reference.trim().to_ascii_lowercase();
    if (8..=32).contains(&prefix.len()) && prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let rows = tx
            .query(
                "SELECT id FROM agent_runs WHERE id::text LIKE $1 || '%'
                 ORDER BY created_at DESC LIMIT 2",
                &[&prefix],
            )
            .await?;
        return Ok(match rows.as_slice() {
            [] => Err(missing(reference)),
            [row] => Ok(row.get(0)),
            _ => {
                let matches: Vec<Uuid> = rows.iter().map(|row| row.get(0)).collect();
                Err(json!({
                    "success": false,
                    "status": "error",
                    "error": format!("Ambiguous agent run ID prefix: {prefix}"),
                    "error_code": "INVALID_ARGUMENTS",
                    "run_id": reference,
                    "matches": matches,
                }))
            }
        });
    }
    Ok(python_uuid(reference)
        .and_then(|id| Uuid::parse_str(&id).ok())
        .ok_or_else(|| missing(reference)))
}

fn missing(reference: &str) -> Value {
    json!({"success": false, "error": format!("No agent found with ID {reference}")})
}
