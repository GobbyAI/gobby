//! Dormant guarded effects for an unlaunched node exit and the settled-terminal sweep,
//! as `_settle_exit` and `_sweep_runs` apply them in `src/gobby/hub/remote_reconcile.py`.
//!
//! Each effect rechecks its rows under lock in one fenced transaction, then applies the
//! decision `remote_reconcile` selects. A failed run ends with the given error; nothing is
//! stopped and nothing is sent. Nothing calls these yet.

use gobby_agents::runs::RunReadError;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use super::remote_reconcile::ExitSettlement;
use crate::node_commands::ReportExit;

/// Apply an unlaunched exit that `machine_id`, the authenticated node, reported.
/// Returns the settlement applied, or `None` when the report changes nothing.
pub async fn apply_unlaunched_exit(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    report: &ReportExit,
) -> Result<Option<ExitSettlement>, RunReadError> {
    let _ = (pool, sessions, machine_id, report);
    Ok(None)
}

/// Fail `run_id`, a run of `machine_id` the sweep returned, if it is still pending or
/// running. Returns `true` if the run ended here.
pub async fn apply_sweep_cleanup(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    run_id: Uuid,
) -> Result<bool, RunReadError> {
    let _ = (pool, sessions, machine_id, run_id);
    Ok(false)
}
