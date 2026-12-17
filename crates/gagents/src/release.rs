//! Dormant releases of what an ended agent session held: its worktrees, its clone, its
//! spawn-lease marker and the record of sandbox diagnostics kept after it.
//!
//! Each runs inside the caller's transaction, which the caller opens (fenced) and orders
//! after the run, terminal and child session rows. None opens a transaction, reads a
//! file or calls a host. Each is idempotent: a repeat finds nothing left to change and
//! reports `0` or `false`. Each writes only for a run whose status is terminal, so a
//! live run keeps what it holds whatever its caller decided.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::termination::SandboxViolations;

/// The terminal run statuses (`RunStatus` in `runs/row.rs`). A status outside the list,
/// a new one included, releases nothing.
macro_rules! ended {
    () => {
        "('success', 'error', 'timeout', 'cancelled')"
    };
}

/// The session `$3` on machine `$1` is bound to run `$2`, which ended on that machine and
/// recorded no other child. Mirrors the admission in `termination.rs`, where a run whose
/// child is still unrecorded is the session's when the session names it.
macro_rules! bound_to_ended_run {
    () => {
        concat!(
            "EXISTS (SELECT 1 FROM sessions s JOIN agent_runs r ON r.id = s.agent_run_id
                 WHERE s.id = $3 AND s.machine_id = $1 AND r.id = $2 AND r.machine_id = $1
                   AND (r.child_session_id IS NULL OR r.child_session_id = s.id)
                   AND r.status IN ",
            ended!(),
            ")"
        )
    };
}

const RELEASE_WORKTREES: &str = concat!(
    "UPDATE worktrees SET agent_session_id = NULL, updated_at = now()
     WHERE machine_id = $1 AND agent_session_id = $3 AND ",
    bound_to_ended_run!()
);

const RELEASE_CLONE: &str = concat!(
    "UPDATE clones SET agent_session_id = NULL, updated_at = now()
     WHERE id = $4 AND machine_id = $1 AND agent_session_id = $3 AND ",
    bound_to_ended_run!()
);

/// Only the run's own marker, or a missing one, is cleared: the run's spawn writes its own
/// id while the run is live, and a successor writes its id on its own row.
const CLEAR_SPAWN_LEASE: &str = concat!(
    "UPDATE agent_runs
     SET resume_metadata_json =
             COALESCE(resume_metadata_json, '{}'::jsonb) || '{\"spawn_lease_run_id\": null}'::jsonb,
         updated_at = now()
     WHERE id = $1
       AND status IN ",
    ended!(),
    "
       AND (resume_metadata_json -> 'spawn_lease_run_id' IS NULL
            OR resume_metadata_json -> 'spawn_lease_run_id' = to_jsonb($1::text))"
);

const MERGE_SANDBOX: &str = concat!(
    "UPDATE agent_runs
     SET resume_metadata_json = jsonb_set(
             COALESCE(resume_metadata_json, '{}'::jsonb),
             '{sandbox}',
             CASE
                 WHEN jsonb_typeof(resume_metadata_json -> 'sandbox') = 'object'
                 THEN resume_metadata_json -> 'sandbox'
                 ELSE '{}'::jsonb
             END || $2::jsonb,
             true),
         updated_at = now()
     WHERE id = $1
       AND status IN ",
    ended!(),
    "
       AND (jsonb_typeof(resume_metadata_json -> 'sandbox') IS DISTINCT FROM 'object'
            OR NOT (resume_metadata_json -> 'sandbox') @> $2::jsonb)"
);

/// Sandbox diagnostics that outlived the run, as absolute paths under the Gobby home's
/// `logs/sandbox-violations`, as Python's `retention_metadata` writes them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxRetention {
    pub violation_path: Option<String>,
    pub settings_path: Option<String>,
}

/// Frees every worktree the session holds on the machine once `run_id`, the run the
/// session is bound to, has ended, and reports how many.
pub async fn release_session_worktrees(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    run_id: Uuid,
    session_id: Uuid,
) -> Result<u64, TransactionError> {
    tx.execute(RELEASE_WORKTREES, &[&machine_id, &run_id, &session_id])
        .await
}

/// Frees the clone while `expected_session_id` still holds it, once `run_id`, the run
/// that session is bound to, has ended.
pub async fn release_clone(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    run_id: Uuid,
    clone_id: Uuid,
    expected_session_id: Uuid,
) -> Result<bool, TransactionError> {
    let freed = tx
        .execute(
            RELEASE_CLONE,
            &[&machine_id, &run_id, &expected_session_id, &clone_id],
        )
        .await?;
    Ok(freed == 1)
}

/// Sets the ended run's spawn-lease marker to JSON null, keeping the key.
pub async fn clear_spawn_lease(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<bool, TransactionError> {
    Ok(tx.execute(CLEAR_SPAWN_LEASE, &[&run_id]).await? == 1)
}

/// Merges the kept paths into the ended run's sandbox record, with the violation counts
/// when the violation log was kept. Writes nothing when nothing was kept.
pub async fn record_sandbox_retention(
    tx: &Transaction<'_>,
    run_id: Uuid,
    retained: &SandboxRetention,
    violations: Option<SandboxViolations>,
) -> Result<bool, TransactionError> {
    let mut patch = Map::new();
    if let Some(path) = &retained.violation_path {
        patch.insert("retained_violation_path".into(), path.as_str().into());
        if let Some(counted) = violations {
            patch.insert("violation_count".into(), counted.count.into());
            patch.insert("violation_count_truncated".into(), counted.truncated.into());
        }
    }
    if let Some(path) = &retained.settings_path {
        patch.insert("retained_settings_path".into(), path.as_str().into());
    }
    if patch.is_empty() {
        return Ok(false);
    }
    let patch = Value::Object(patch);
    Ok(tx.execute(MERGE_SANDBOX, &[&run_id, &patch]).await? == 1)
}
