//! Run-bound holds for remote terminals whose process group may still be alive.

use gobby_core::postgres_pool::Transaction;
use gobby_terminals::repository::Terminal;
use serde_json::json;
use uuid::Uuid;

use crate::runs::RunReadError;

const NORMALIZE_METADATA: &str = "CASE
    WHEN jsonb_typeof(resume_metadata_json) = 'string'
        AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
    THEN (resume_metadata_json #>> '{}')::jsonb
    ELSE resume_metadata_json
END";

/// Read a run's workspace hold while the caller holds that run's row lock.
pub async fn run_workspace_held_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<bool, RunReadError> {
    held_in(tx, Some(run_id), None, None).await
}

pub(crate) async fn workspace_held_in(
    tx: &Transaction<'_>,
    worktree_id: Uuid,
    machine_id: Uuid,
) -> Result<bool, RunReadError> {
    held_in(tx, None, Some(worktree_id), Some(machine_id)).await
}

async fn held_in(
    tx: &Transaction<'_>,
    run_id: Option<Uuid>,
    worktree_id: Option<Uuid>,
    machine_id: Option<Uuid>,
) -> Result<bool, RunReadError> {
    // Only a well-formed marker for another run can be ignored. An unreadable marker
    // may hold this workspace and must block both per-run and per-worktree cleanup.
    let sql = format!(
        "SELECT EXISTS (
             SELECT 1 FROM agent_runs r
             CROSS JOIN LATERAL (SELECT ({NORMALIZE_METADATA}) -> 'remote_stop' AS marker) decoded
             WHERE (r.id = $1 OR (r.worktree_id = $2 AND r.machine_id = $3))
             AND (
                 (jsonb_typeof(resume_metadata_json) = 'string'
                  AND NOT pg_input_is_valid(resume_metadata_json #>> '{{}}', 'jsonb'))
                 OR (marker IS NOT NULL AND NOT CASE WHEN
                     jsonb_typeof(marker) = 'object'
                     AND jsonb_typeof(marker -> 'run_id') = 'string'
                     AND pg_input_is_valid(marker ->> 'run_id', 'uuid')
                     AND jsonb_typeof(marker -> 'machine_id') = 'string'
                     AND pg_input_is_valid(marker ->> 'machine_id', 'uuid')
                     AND jsonb_typeof(marker -> 'terminal_id') = 'string'
                     AND pg_input_is_valid(marker ->> 'terminal_id', 'uuid')
                     AND jsonb_typeof(marker -> 'attempt_generation') = 'number'
                     AND pg_input_is_valid(marker ->> 'attempt_generation', 'integer')
                     AND jsonb_typeof(marker -> 'workspace_held') = 'boolean'
                     AND (jsonb_typeof(marker -> 'expected_host_epoch') = 'null'
                          OR (jsonb_typeof(marker -> 'expected_host_epoch') = 'string'
                              AND marker ->> 'expected_host_epoch' <> ''))
                     AND (marker -> 'terminal_stop_pending' IS NULL
                          OR jsonb_typeof(marker -> 'terminal_stop_pending') = 'boolean')
                     THEN (marker ->> 'run_id')::uuid <> r.id
                          AND (marker ->> 'attempt_generation')::integer > 0
                     ELSE false END)
             )
         )"
    );
    let row = tx
        .query_one(&sql, &[&run_id, &worktree_id, &machine_id])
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
    fn identity(&self) -> String {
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

fn stop_marker(run_id: Uuid, terminal: &Terminal) -> RemoteStop<'_> {
    RemoteStop {
        run_id,
        machine_id: terminal.machine_id,
        terminal_id: terminal.id,
        attempt_generation: terminal.attempt_generation,
        expected_host_epoch: terminal.host_epoch.as_deref(),
    }
}

/// The caller holds the matching run and terminal rows in a fenced transaction.
pub async fn hold_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    terminal: &Terminal,
) -> Result<(), RunReadError> {
    let identity = stop_marker(run_id, terminal).identity();
    let sql = format!(
        "WITH normalized AS (
             SELECT {NORMALIZE_METADATA} AS metadata
             FROM agent_runs WHERE id = $1 AND machine_id = $2 FOR UPDATE
         ), inserted AS (
             UPDATE agent_runs SET resume_metadata_json = jsonb_set(
                 COALESCE(NULLIF(metadata, 'null'::jsonb), '{{}}'::jsonb),
                 '{{remote_stop}}', $3::text::jsonb || '{{\"terminal_stop_pending\": true}}'::jsonb)
             FROM normalized WHERE id = $1 AND machine_id = $2
                 AND (metadata IS NULL OR jsonb_typeof(metadata) IN ('null', 'object'))
                 AND metadata -> 'remote_stop' IS NULL
             RETURNING 1
         )
         SELECT EXISTS (SELECT 1 FROM inserted) OR EXISTS (
             SELECT 1 FROM normalized
             WHERE (metadata -> 'remote_stop') @> $3::text::jsonb
                 AND (metadata #> '{{remote_stop,terminal_stop_pending}}' IS NULL
                      OR jsonb_typeof(metadata #> '{{remote_stop,terminal_stop_pending}}') = 'boolean')
         )"
    );
    let row = tx
        .query_one(&sql, &[&run_id, &terminal.machine_id, &identity])
        .await?;
    if row.get(0) {
        Ok(())
    } else {
        Err(RunReadError::RemoteStopHoldConflict)
    }
}

/// Record group stop for this exact held attempt. Authority over the workspace is separate.
pub async fn record_terminal_stopped_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    terminal: &Terminal,
) -> Result<bool, RunReadError> {
    let identity = stop_marker(run_id, terminal).identity();
    let sql = format!(
        "WITH normalized AS (
             SELECT {NORMALIZE_METADATA} AS metadata
             FROM agent_runs WHERE id = $1 AND machine_id = $2
         ), matched AS (
             SELECT metadata FROM normalized
             WHERE (metadata -> 'remote_stop') @> $3::text::jsonb
                 AND (metadata #> '{{remote_stop,terminal_stop_pending}}' IS NULL
                      OR jsonb_typeof(metadata #> '{{remote_stop,terminal_stop_pending}}') = 'boolean')
         ), recorded AS (
             UPDATE agent_runs SET resume_metadata_json = jsonb_set(
                 metadata, '{{remote_stop,terminal_stop_pending}}', 'false'::jsonb)
             FROM matched WHERE id = $1 AND machine_id = $2
                 AND metadata #> '{{remote_stop,terminal_stop_pending}}' IS DISTINCT FROM 'false'::jsonb
             RETURNING 1
         )
         SELECT EXISTS (SELECT 1 FROM matched)"
    );
    let row = tx
        .query_one(&sql, &[&run_id, &terminal.machine_id, &identity])
        .await?;
    Ok(row.get(0))
}

/// Mark a held attempt as eligible for prompt-failure effect replay.
pub(crate) async fn hold_prompt_failure_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    terminal: &Terminal,
) -> Result<(), RunReadError> {
    hold_in(tx, run_id, terminal).await?;
    let sql = format!(
        "UPDATE agent_runs SET resume_metadata_json = jsonb_set(
             {NORMALIZE_METADATA}, '{{remote_stop,prompt_failure}}', 'true'::jsonb)
         WHERE id = $1"
    );
    tx.execute(&sql, &[&run_id]).await?;
    Ok(())
}

/// Read the stop obligation of an exact prompt-failure hold under the run lock.
pub async fn prompt_failure_stop_pending_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    terminal: &Terminal,
) -> Result<Option<bool>, RunReadError> {
    let identity = stop_marker(run_id, terminal).identity();
    let sql = format!(
        "WITH normalized AS (
             SELECT {NORMALIZE_METADATA} AS metadata
             FROM agent_runs WHERE id = $1 AND machine_id = $2
         )
         SELECT metadata #> '{{remote_stop,terminal_stop_pending}}' IS DISTINCT FROM 'false'::jsonb
         FROM normalized WHERE (metadata -> 'remote_stop') @> $3::text::jsonb
             AND metadata #> '{{remote_stop,prompt_failure}}' = 'true'::jsonb
             AND (metadata #> '{{remote_stop,terminal_stop_pending}}' IS NULL
                  OR jsonb_typeof(metadata #> '{{remote_stop,terminal_stop_pending}}') = 'boolean')"
    );
    let row = tx
        .query_opt(&sql, &[&run_id, &terminal.machine_id, &identity])
        .await?;
    Ok(row.map(|row| row.get(0)))
}
