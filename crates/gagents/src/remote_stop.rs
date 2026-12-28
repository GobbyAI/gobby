//! Run-bound holds for remote terminals whose process group may still be alive.

use gobby_core::postgres_pool::Transaction;
use gobby_terminals::repository::Terminal;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::runs::RunReadError;

pub(crate) const NORMALIZE_METADATA: &str = "CASE
    WHEN jsonb_typeof(resume_metadata_json) = 'string'
        AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
    THEN (resume_metadata_json #>> '{}')::jsonb
    ELSE resume_metadata_json
END";

/// Durable prompt-failure effects, independent of the terminal's stop obligation.
#[derive(Clone, Copy, Debug)]
pub struct PromptFailureRecovery {
    pub run_id: Uuid,
    pub machine_id: Uuid,
    pub revoke_pending: bool,
}

impl PromptFailureRecovery {
    fn as_value(&self) -> Value {
        json!({
            "run_id": self.run_id,
            "machine_id": self.machine_id,
            "revoke_pending": self.revoke_pending,
        })
    }
}

pub(crate) async fn record_prompt_failure_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    machine_id: Uuid,
) -> Result<(), RunReadError> {
    let record = PromptFailureRecovery {
        run_id,
        machine_id,
        revoke_pending: true,
    };
    let sql = format!(
        "UPDATE agent_runs SET resume_metadata_json = jsonb_set(
             CASE WHEN jsonb_typeof({NORMALIZE_METADATA}) = 'object' THEN {NORMALIZE_METADATA}
                  ELSE '{{}}'::jsonb END,
             '{{remote_prompt_failure}}', $2)
         WHERE id = $1"
    );
    tx.execute(&sql, &[&run_id, &record.as_value()]).await?;
    Ok(())
}

/// Read and authenticate the recovery record against its locked run row.
pub async fn prompt_failure_recovery_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<Option<PromptFailureRecovery>, RunReadError> {
    let sql = format!(
        "SELECT machine_id, ({NORMALIZE_METADATA}) -> 'remote_prompt_failure'
         FROM agent_runs WHERE id = $1 AND status = 'error' FOR UPDATE"
    );
    let Some(row) = tx.query_opt(&sql, &[&run_id]).await? else {
        return Ok(None);
    };
    let Some(value) = row.get::<_, Option<Value>>(1) else {
        return Ok(None);
    };
    let invalid = || RunReadError::Decode {
        column: "remote_prompt_failure",
    };
    let record = PromptFailureRecovery {
        run_id,
        machine_id: row.get::<_, Option<Uuid>>(0).ok_or_else(invalid)?,
        revoke_pending: value["revoke_pending"].as_bool().ok_or_else(invalid)?,
    };
    if value != record.as_value() {
        return Err(invalid());
    }
    Ok(Some(record))
}

/// Settle only the revoke obligation for the same observed, locked record.
pub async fn record_prompt_revoked_in(
    tx: &Transaction<'_>,
    record: PromptFailureRecovery,
) -> Result<(), RunReadError> {
    let sql = format!(
        "UPDATE agent_runs SET resume_metadata_json = jsonb_set(
             {NORMALIZE_METADATA}, '{{remote_prompt_failure,revoke_pending}}', 'false'::jsonb)
         WHERE id = $1 AND machine_id = $2 AND status = 'error'
           AND ({NORMALIZE_METADATA}) -> 'remote_prompt_failure' = $3"
    );
    tx.execute(
        &sql,
        &[&record.run_id, &record.machine_id, &record.as_value()],
    )
    .await?;
    Ok(())
}

/// Read one oldest-first batch of prompt-failure recovery candidates.
pub async fn prompt_failure_candidates_in(
    tx: &Transaction<'_>,
    limit: i64,
) -> Result<Vec<Uuid>, RunReadError> {
    let sql = format!(
        "SELECT id FROM agent_runs, LATERAL (SELECT {NORMALIZE_METADATA} AS metadata) normalized
         WHERE status = 'error' AND jsonb_typeof(metadata) = 'object'
           AND metadata ? 'remote_prompt_failure'
           AND (metadata -> 'remote_prompt_failure' IS DISTINCT FROM
                    jsonb_build_object('run_id', id, 'machine_id', machine_id, 'revoke_pending', false)
                OR (metadata #> '{{remote_stop,prompt_failure}}' = 'true'::jsonb
                    AND metadata #> '{{remote_stop,terminal_stop_pending}}' IS DISTINCT FROM 'false'::jsonb)
                OR EXISTS (SELECT 1 FROM completion_subscribers WHERE completion_id = agent_runs.id))
         ORDER BY metadata -> 'remote_prompt_retry_at' NULLS FIRST, completed_at, id
         LIMIT $1 FOR UPDATE OF agent_runs SKIP LOCKED"
    );
    Ok(tx
        .query(&sql, &[&limit])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// Record a scheduled attempt even if its recovery record cannot be trusted.
pub async fn mark_prompt_retry_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<bool, RunReadError> {
    let sql = format!(
        "WITH candidate AS (
             SELECT id FROM agent_runs WHERE id = $1 AND status = 'error'
               AND jsonb_typeof({NORMALIZE_METADATA}) = 'object'
               AND ({NORMALIZE_METADATA}) ? 'remote_prompt_failure'
             FOR UPDATE SKIP LOCKED
         )
         UPDATE agent_runs SET resume_metadata_json = jsonb_set(
             {NORMALIZE_METADATA}, '{{remote_prompt_retry_at}}',
             to_jsonb(extract(epoch from clock_timestamp())))
         WHERE id = (SELECT id FROM candidate)"
    );
    Ok(tx.execute(&sql, &[&run_id]).await? == 1)
}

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
