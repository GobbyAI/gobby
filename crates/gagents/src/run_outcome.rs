//! What a run's stored row tells its waiters.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::completion_wait::{CompletionRead, CompletionUnread, DurableCompletion};
use crate::parked::CAN_STILL_END;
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
/// # Errors
///
/// The read failed, or the row holds an unknown status.
pub async fn get_run_outcome(pool: &Pool, run_id: Uuid) -> Result<DurableCompletion, RunReadError> {
    pool.read_snapshot(async |tx| {
        // A resumed run starts with a copy of the original's metadata, so a result counts only
        // when it names this run.
        let Some(row) = tx
            .query_opt(
                &format!(
                    "SELECT run.status, run.terminal_reason, run.error, {CAN_STILL_END},
                         CASE WHEN run.resume_metadata_json #>> '{{completion,run_id}}'
                                 = run.id::text
                             THEN run.resume_metadata_json -> 'completion'
                         END
                     FROM agent_runs AS run WHERE run.id = $1"
                ),
                &[&run_id],
            )
            .await?
        else {
            return Ok(DurableCompletion::Missing);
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
    })
    .await
}
