//! What a run's stored row tells its waiters.

use std::collections::HashSet;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::completion_wait::{CompletionRead, CompletionUnread, DurableCompletion};
use crate::parked::CAN_STILL_END;
use crate::run_list_route::{LISTED, projection};
use crate::runs::{RunReadError, RunStatus};
use crate::termination::{status_from_stored, stored_text};

/// Answers waits on agent runs from their rows.
pub struct RunOutcomes<'a>(pub &'a Pool);

impl CompletionRead for RunOutcomes<'_> {
    fn read(&self, run_id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        Box::pin(async move {
            get_run_outcome(self.0, run_id)
                .await
                .map_err(|_| CompletionUnread)
        })
    }
}

/// Reads whether the run has ended and the result its waiters get.
///
/// An ending at the agent's own request stored that result under `completion` in the run's
/// metadata. A stored status other than success replaces the result's status and error. A run
/// with no such result ended another way, so its status comes from the row alone, as
/// `agent_exit_public_status` maps it in `src/gobby/agents/run_completion.py`.
///
/// A run the daemon stopped and another run resumed answers with its successor, following
/// `daemon_stop_resume_consumed_by_run_id` as `_follow_daemon_resume_chain` does in
/// `src/gobby/mcp_proxy/tools/agents_query_tools.py`: only a nonempty string pointer counts, and a
/// successor that names no stored run is still pending.
///
/// # Errors
///
/// The read failed, the row holds an unknown status, or the resume chain returns to a run it
/// already passed.
pub async fn get_run_outcome(pool: &Pool, run_id: Uuid) -> Result<DurableCompletion, RunReadError> {
    pool.read_snapshot(async |tx| get_run_outcome_in(tx, run_id).await)
        .await
}

/// Read a run's outcome in a caller's transaction. Callers that return this data to
/// a user must establish visibility for the run and any successor first.
///
/// # Errors
/// The read failed or a stored run status or successor chain is invalid.
pub async fn get_run_outcome_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<DurableCompletion, RunReadError> {
    // A resumed run starts with a copy of the original's metadata, so a result counts only
    // when it names this run.
    let query = format!(
        "SELECT run.status, run.terminal_reason, run.error, {CAN_STILL_END},
                 CASE WHEN run.resume_metadata_json #>> '{{completion,run_id}}' = run.id::text
                     THEN run.resume_metadata_json -> 'completion'
                 END,
                 CASE WHEN jsonb_typeof(
                         run.resume_metadata_json -> 'daemon_stop_resume_consumed_by_run_id'
                     ) = 'string'
                     THEN NULLIF(
                         run.resume_metadata_json ->> 'daemon_stop_resume_consumed_by_run_id', ''
                     )
                 END
             FROM agent_runs AS run WHERE run.id = $1"
    );
    // A run the daemon stopped and resumed answers with the run that took it over.
    let mut run_id = run_id;
    let mut passed = HashSet::new();
    let row = loop {
        let Some(row) = tx.query_opt(&query, &[&run_id]).await? else {
            return Ok(if passed.is_empty() {
                DurableCompletion::Missing
            } else {
                DurableCompletion::Pending
            });
        };
        passed.insert(run_id);
        let Some(successor) = row.get::<_, Option<&str>>(5) else {
            break row;
        };
        let Ok(successor) = Uuid::parse_str(successor) else {
            return Ok(DurableCompletion::Pending);
        };
        if passed.contains(&successor) {
            return Err(RunReadError::ResumeChain);
        }
        run_id = successor;
    };
    if row.get(3) {
        return Ok(DurableCompletion::Pending);
    }
    let status = status_from_stored(row.get(0))?;
    let mut result = match row.get(4) {
        Some(Value::Object(composed)) => composed,
        _ => Map::from_iter([
            ("run_id".to_owned(), json!(run_id.to_string())),
            (
                "status".to_owned(),
                json!(match row.get(1) {
                    Some("task_blocker") => "blocked",
                    Some("early_exit") => "incomplete",
                    _ => "success",
                }),
            ),
        ]),
    };
    if status != RunStatus::Success {
        result.insert("status".to_owned(), json!(stored_text(status)));
        result.remove("error");
        if let Some(error) = row.get::<_, Option<&str>>(2) {
            result.insert("error".to_owned(), json!(error));
        }
    }
    Ok(DurableCompletion::Settled(Value::Object(result)))
}

/// Read the shared coordinator projection for a run already admitted by the caller.
/// # Errors
/// The hub read or projection failed.
pub async fn get_run_progress_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<Map<String, Value>, RunReadError> {
    let Some(row) = tx.query_opt(LISTED, &[&[run_id].as_slice()]).await? else {
        return Ok(Map::new());
    };
    let Value::Object(mut payload) = projection(&row, chrono::Utc::now())? else {
        return Ok(Map::new());
    };
    Ok([
        "child_status",
        "wait_kind",
        "blocked_on_parent",
        "last_progress_at",
        "progress_age_seconds",
        "stall_suspected",
        "tool_calls_count",
        "turns_used",
    ]
    .into_iter()
    .filter_map(|key| payload.remove(key).map(|value| (key.to_owned(), value)))
    .collect())
}
