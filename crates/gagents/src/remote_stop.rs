//! Run-bound holds for remote terminals whose process group may still be alive.

use gobby_core::postgres_pool::Transaction;
use gobby_terminals::repository::Terminal;
use serde_json::json;
use uuid::Uuid;

use crate::runs::RunReadError;

/// Read a run's workspace hold while the caller holds that run's row lock.
pub async fn run_workspace_held_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<bool, RunReadError> {
    let row = tx
        .query_one(
            "SELECT COALESCE(
                 marker ->> 'run_id' = r.id::text
                 AND marker ->> 'machine_id' = r.machine_id::text
                 AND marker -> 'workspace_held' = 'true'::jsonb, false)
             FROM agent_runs r, LATERAL (
                 SELECT CASE WHEN jsonb_typeof(resume_metadata_json) = 'string'
                              AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
                             THEN (resume_metadata_json #>> '{}')::jsonb
                             ELSE resume_metadata_json END -> 'remote_stop' AS marker
             ) normalized
             WHERE r.id = $1",
            &[&run_id],
        )
        .await?;
    Ok(row.get(0))
}

pub(crate) async fn workspace_held_in(
    tx: &Transaction<'_>,
    worktree_id: Uuid,
    machine_id: Uuid,
) -> Result<bool, RunReadError> {
    let row = tx
        .query_one(
            "SELECT EXISTS (
            SELECT 1 FROM agent_runs r, LATERAL (
                SELECT CASE WHEN jsonb_typeof(resume_metadata_json) = 'string'
                             AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
                            THEN (resume_metadata_json #>> '{}')::jsonb
                            ELSE resume_metadata_json END -> 'remote_stop' AS marker
            ) normalized
            WHERE r.worktree_id = $1 AND r.machine_id = $2
              AND marker ->> 'run_id' = r.id::text
              AND marker ->> 'machine_id' = r.machine_id::text
              AND marker -> 'workspace_held' = 'true'::jsonb
         )",
            &[&worktree_id, &machine_id],
        )
        .await?;
    Ok(row.get(0))
}

struct RemoteStop<'a> {
    run_id: Uuid,
    machine_id: Uuid,
    terminal_id: Uuid,
    attempt_generation: i32,
    expected_host_epoch: Option<&'a str>,
}

impl RemoteStop<'_> {
    fn encode(&self) -> String {
        json!({
            "run_id": self.run_id,
            "machine_id": self.machine_id,
            "terminal_id": self.terminal_id,
            "attempt_generation": self.attempt_generation,
            "expected_host_epoch": self.expected_host_epoch,
            "workspace_held": true,
        })
        .to_string()
    }
}

/// The caller holds the matching run and terminal rows in a fenced transaction.
pub async fn hold_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    terminal: &Terminal,
) -> Result<(), RunReadError> {
    let marker = RemoteStop {
        run_id,
        machine_id: terminal.machine_id,
        terminal_id: terminal.id,
        attempt_generation: terminal.attempt_generation,
        expected_host_epoch: terminal.host_epoch.as_deref(),
    };
    let encoded = marker.encode();
    tx.execute(
        "WITH normalized AS (
             SELECT CASE WHEN jsonb_typeof(resume_metadata_json) = 'string'
                          AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
                         THEN (resume_metadata_json #>> '{}')::jsonb
                         ELSE resume_metadata_json END AS metadata
             FROM agent_runs WHERE id = $1 AND machine_id = $2
         )
         UPDATE agent_runs SET resume_metadata_json = jsonb_set(
             CASE WHEN jsonb_typeof(metadata) = 'object' THEN metadata ELSE '{}'::jsonb END,
             '{remote_stop}', $3::text::jsonb)
         FROM normalized WHERE id = $1 AND machine_id = $2 AND metadata -> 'remote_stop' IS NULL",
        &[&run_id, &terminal.machine_id, &encoded],
    )
    .await?;
    Ok(())
}
