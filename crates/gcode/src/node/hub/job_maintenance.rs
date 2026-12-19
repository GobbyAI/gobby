//! Hub rows and the stale-selector reconcile of the code-index maintenance pass: the port of
//! `_registry_state` and `_reconcile_stale_selector` (src/gobby/code_index/maintenance.py
//! :340-377) over `get_registry_project` and `delete_project_index` (`_storage/projects.py`
//! :113-145) and `record_projection_cleanup_failure` (`_storage/projection_cleanup.py`
//! :14-31). The pass driver and its traits live in gobby-codeindex.
//!
//! Python cleared a stale project's projections through a launched `gcode graph clear` and
//! `gcode vector clear`; [`clear_projections`] runs the same two clears in process, under the
//! same exclusive project lock. The end state and the failure row are Python's.

use postgres::Client;

use crate::config::Context;

/// How a stale selector's reconcile ended (`_reconcile_stale_selector`'s return value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// The machine's selector is gone.
    Reconciled,
    /// A projection clear failed: the selector stays and a cleanup row records the attempt.
    Failed,
}

/// `(exists, deleted)` for the project's hub registry row (projects.py:113-121).
pub fn registry_state(_conn: &mut Client, _project_id: &str) -> anyhow::Result<(bool, bool)> {
    todo!("4958: registry_state")
}

/// `_reconcile_stale_selector` (maintenance.py:345-377). A project with a registry row,
/// deleted or not, has its projections cleared first by `clear`; a failed clear records one
/// `graph` cleanup row with error `reconcile:<reason>` and keeps the selector. Otherwise the
/// machine's own selector is deleted, and every other machine's is kept.
pub fn reconcile_stale_selector(
    _conn: &mut Client,
    _machine_id: &str,
    _project_id: &str,
    _reason: &str,
    _clear: impl FnOnce() -> Result<(), String>,
) -> anyhow::Result<ReconcileOutcome> {
    todo!("4958: reconcile_stale_selector")
}

/// `gcode graph clear --project-id` then `gcode vector clear --project-id`, in process: the
/// graph projection, then the vector sync stamps and the project's points, under the
/// exclusive project lock the commands take (dispatch.rs `GraphCommand::Clear`,
/// `VectorCommand::Clear`).
pub fn clear_projections(_ctx: &Context) -> anyhow::Result<()> {
    todo!("4958: clear_projections")
}

#[cfg(all(test, gcode_postgres_tests))]
mod tests;
