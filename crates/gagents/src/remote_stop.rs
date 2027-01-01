//! Run-bound holds for remote terminals whose process group may still be alive.

use gobby_core::postgres_pool::{Transaction, TransactionError};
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

const NON_OBJECT_METADATA: &str = "jsonb_typeof(metadata) NOT IN ('null', 'object')";
const UNREADABLE_METADATA: &str = "(jsonb_typeof(resume_metadata_json) = 'string'
    AND NOT pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb'))";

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
        "WITH normalized AS (
             SELECT {NORMALIZE_METADATA} AS metadata FROM agent_runs WHERE id = $1
         )
         UPDATE agent_runs SET resume_metadata_json = jsonb_set(
             COALESCE(NULLIF(metadata, 'null'::jsonb), '{{}}'::jsonb),
             '{{remote_prompt_failure}}', $2)
         FROM normalized WHERE id = $1
             AND (metadata IS NULL OR jsonb_typeof(metadata) IN ('null', 'object'))"
    );
    if tx.execute(&sql, &[&run_id, &record.as_value()]).await? == 1 {
        Ok(())
    } else {
        Err(RunReadError::RemoteStopHoldConflict)
    }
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
    run_marker_blocks_in(tx, run_id, NON_OBJECT_METADATA).await
}

/// Session-end settlement accepts readable legacy metadata without a marker.
pub(crate) async fn run_settlement_held_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<bool, RunReadError> {
    run_marker_blocks_in(tx, run_id, UNREADABLE_METADATA).await
}

async fn run_marker_blocks_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    metadata_blocks: &str,
) -> Result<bool, RunReadError> {
    let blocks = marker_blocks(metadata_blocks, "true");
    let sql = format!("SELECT EXISTS (SELECT 1 FROM agent_runs r {blocks} AND r.id = $1)");
    Ok(tx.query_one(&sql, &[&run_id]).await?.get(0))
}

/// Whether an earlier run may still work in the registered checkout that contains `path`:
/// its hold stands, or an operator released it and its exact stop is not proven yet.
pub async fn checkout_blocked_in(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    path: &str,
) -> Result<bool, TransactionError> {
    let blocks = marker_blocks(
        NON_OBJECT_METADATA,
        "marker -> 'terminal_stop_pending' = 'false'::jsonb",
    );
    // A run launched by path carries no checkout ID, so its session's path is read too.
    let sql = format!(
        "WITH checkout AS (
             SELECT id AS worktree_id, NULL::uuid AS clone_id,
                    rtrim(worktree_path, '/') || '/' AS root
             FROM worktrees WHERE machine_id = $1
             UNION ALL
             SELECT NULL, id, rtrim(clone_path, '/') || '/' FROM clones WHERE machine_id = $1
         )
         SELECT EXISTS (
             SELECT 1 FROM checkout c JOIN agent_runs r ON r.machine_id = $1
             {blocks}
             AND starts_with(rtrim($2::text, '/') || '/', c.root)
             AND (r.worktree_id = c.worktree_id OR r.clone_id = c.clone_id OR EXISTS (
                 SELECT 1 FROM sessions s WHERE s.id = r.child_session_id
                     AND starts_with(rtrim(s.workspace_path, '/') || '/', c.root)))
         )"
    );
    Ok(tx.query_one(&sql, &[&machine_id, &path]).await?.get(0))
}

/// Join and filter the runs `r` whose marker blocks. A readable marker is ignored when it
/// names another run, or when an operator released it and `released_when` holds.
/// `metadata_blocks` selects which outer metadata shapes block the caller.
fn marker_blocks(metadata_blocks: &str, released_when: &str) -> String {
    format!(
        "CROSS JOIN LATERAL (SELECT {NORMALIZE_METADATA} AS metadata) normalized
             CROSS JOIN LATERAL (SELECT metadata -> 'remote_stop' AS marker) decoded
             WHERE (
                 {metadata_blocks}
                 OR (marker IS NOT NULL AND NOT COALESCE(CASE WHEN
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
                     THEN (marker ->> 'attempt_generation')::integer > 0
                          AND ((marker ->> 'run_id')::uuid <> r.id
                               OR (marker -> 'workspace_held' = 'false'::jsonb
                                   AND jsonb_typeof(marker #> '{{released,by}}') = 'string'
                                   AND marker #>> '{{released,by}}' <> ''
                                   AND jsonb_typeof(marker #> '{{released,at}}') = 'string'
                                   AND marker #>> '{{released,at}}' <> ''
                                   AND jsonb_typeof(marker #> '{{released,reason}}') = 'string'
                                   AND marker #>> '{{released,reason}}' <> ''
                                   AND {released_when}))
                     ELSE false END, false))
             )"
    )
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
                 '{{remote_stop}}', $3::text::jsonb
                     || '{{\"workspace_held\": true, \"terminal_stop_pending\": true}}'::jsonb)
             FROM normalized WHERE id = $1 AND machine_id = $2
                 AND (metadata IS NULL OR jsonb_typeof(metadata) IN ('null', 'object'))
                 AND metadata -> 'remote_stop' IS NULL
             RETURNING 1
         )
         SELECT EXISTS (SELECT 1 FROM inserted) OR EXISTS (
             SELECT 1 FROM normalized
             WHERE (metadata -> 'remote_stop')
                     @> ($3::text::jsonb || '{{\"workspace_held\": true}}'::jsonb)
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

/// The attempt a held marker names. `None` when a field is missing or unreadable.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HeldStop {
    pub machine_id: Uuid,
    pub terminal_id: Uuid,
    pub attempt_generation: i32,
    pub expected_host_epoch: Option<String>,
}

impl HeldStop {
    fn read(marker: &Value, run_id: Uuid) -> Option<Self> {
        let id = |field: &str| Uuid::parse_str(marker[field].as_str()?).ok();
        let expected_host_epoch = match marker.get("expected_host_epoch")? {
            Value::Null => None,
            epoch => Some(epoch.as_str().filter(|epoch| !epoch.is_empty())?.to_owned()),
        };
        let stop_readable = marker
            .get("terminal_stop_pending")
            .is_none_or(Value::is_boolean);
        let attempt_generation = i32::try_from(marker["attempt_generation"].as_i64()?).ok()?;
        (id("run_id")? == run_id
            && attempt_generation > 0
            && marker["workspace_held"] == true
            && stop_readable)
            .then_some(Self {
                machine_id: id("machine_id")?,
                terminal_id: id("terminal_id")?,
                attempt_generation,
                expected_host_epoch,
            })
    }
}

/// Read the marker of a held run whose row the caller has locked.
pub(crate) async fn held_stop_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<Option<HeldStop>, RunReadError> {
    let sql =
        format!("SELECT ({NORMALIZE_METADATA}) -> 'remote_stop' FROM agent_runs WHERE id = $1");
    let marker: Option<Value> = tx.query_one(&sql, &[&run_id]).await?.get(0);
    Ok(marker.and_then(|marker| HeldStop::read(&marker, run_id)))
}

/// End the workspace hold of a locked run. The stop obligation stays, and the prompt-failure
/// flag makes the existing replay deliver it once the machine is back.
pub(crate) async fn release_hold_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    by: &str,
    reason: &str,
) -> Result<(), RunReadError> {
    let sql = format!(
        "UPDATE agent_runs SET resume_metadata_json = jsonb_set(
             {NORMALIZE_METADATA}, '{{remote_stop}}',
             ({NORMALIZE_METADATA}) -> 'remote_stop' || jsonb_build_object(
                 'workspace_held', false, 'prompt_failure', true,
                 'released', jsonb_build_object(
                     'by', $2::text, 'at', clock_timestamp(), 'reason', $3::text)))
         WHERE id = $1"
    );
    tx.execute(&sql, &[&run_id, &by, &reason]).await?;
    Ok(())
}

/// Record group stop for this exact held or released attempt. Authority over the workspace
/// is separate.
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

/// Read the stop obligation of an exact prompt-failure hold, standing or released, under the
/// run lock.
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
