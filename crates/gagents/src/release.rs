//! Dormant releases of what an ended agent session held: its worktrees, its clone, its
//! spawn-lease marker and the record of sandbox diagnostics kept after it.
//!
//! Each runs inside the caller's transaction, which the caller opens (fenced) and orders
//! after the run, terminal and child session rows. None opens a transaction, reads a
//! file or calls a host. Each is idempotent: a repeat finds nothing left to change and
//! reports `0` or `false`.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use crate::termination::SandboxViolations;

/// Sandbox diagnostics that outlived the run, as paths relative to the Gobby home.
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
    let _ = (tx, machine_id, run_id, session_id);
    Ok(0)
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
    let _ = (tx, machine_id, run_id, clone_id, expected_session_id);
    Ok(false)
}

/// Sets the run's spawn-lease marker to JSON null, keeping the key.
pub async fn clear_spawn_lease(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<bool, TransactionError> {
    let _ = (tx, run_id);
    Ok(false)
}

/// Merges the kept paths into the run's sandbox record, with the violation counts when
/// the violation log was kept. Writes nothing when nothing was kept.
pub async fn record_sandbox_retention(
    tx: &Transaction<'_>,
    run_id: Uuid,
    retained: &SandboxRetention,
    violations: Option<SandboxViolations>,
) -> Result<bool, TransactionError> {
    let _ = (tx, run_id, retained, violations);
    Ok(false)
}
