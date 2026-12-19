//! Hub rows and the stale-selector reconcile of the code-index maintenance pass: the port of
//! `_registry_state` and `_reconcile_stale_selector` (src/gobby/code_index/maintenance.py
//! :340-377) over `get_registry_project` and `delete_project_index` (`_storage/projects.py`
//! :113-145) and `record_projection_cleanup_failure` (`_storage/projection_cleanup.py`
//! :14-31). The pass driver and its traits live in gobby-codeindex.
//!
//! Python cleared a stale project's projections through a launched `gcode graph clear` and
//! `gcode vector clear`; [`clear_projections`] runs the same two clears in process, under the
//! same exclusive project lock. The end state and the failure row are Python's.
//!
//! The orphan sweep's hub rows are here too: the hub-wide orphan list, the purge that checks
//! the orphan predicate again in its own transaction, the rootless graph-listing targets and
//! the adoption of unknown graph namespaces (`_storage/projects.py:99-260`).

use postgres::Client;

use crate::config::Context;
use crate::db;
use crate::index_lock::with_exclusive_project_lock;
use crate::node::hub::job_sync;

/// How a stale selector's reconcile ended (`_reconcile_stale_selector`'s return value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// The machine's selector is gone.
    Reconciled,
    /// A projection clear failed: the selector stays and a cleanup row records the attempt.
    Failed,
}

/// `(exists, deleted)` for the project's hub registry row (projects.py:113-121).
pub fn registry_state(conn: &mut Client, project_id: &str) -> anyhow::Result<(bool, bool)> {
    let project = db::id_param(project_id)?;
    let row = conn.query_opt(
        "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1",
        &[&project],
    )?;
    Ok(row.map_or((false, false), |row| (true, row.get(0))))
}

/// `_reconcile_stale_selector` (maintenance.py:345-377). A project with a registry row,
/// deleted or not, has its projections cleared first by `clear`; a failed clear records one
/// `graph` cleanup row with error `reconcile:<reason>` and keeps the selector. Otherwise the
/// machine's own selector is deleted, and every other machine's is kept.
///
/// `clear`'s error text reaches the log as given, so the caller redacts it first.
pub fn reconcile_stale_selector(
    conn: &mut Client,
    machine_id: &str,
    project_id: &str,
    reason: &str,
    clear: impl FnOnce() -> Result<(), String>,
) -> anyhow::Result<ReconcileOutcome> {
    let (exists, _deleted) = registry_state(conn, project_id)?;
    if exists && let Err(error) = clear() {
        log::warn!(
            "Failed to clear projections for stale code-index project {project_id} ({reason}): \
             {error}"
        );
        let project = db::id_param(project_id)?;
        let last_error = format!("reconcile:{reason}");
        conn.execute(
            "INSERT INTO code_index_projection_cleanup_pending
                (project_id, store, attempts, last_error)
             VALUES ($1, 'graph', 1, $2)
             ON CONFLICT (project_id, store) DO UPDATE
             SET attempts = code_index_projection_cleanup_pending.attempts + 1,
                 last_error = excluded.last_error, updated_at = now()",
            &[&project, &last_error],
        )?;
        return Ok(ReconcileOutcome::Failed);
    }
    job_sync::purge_project(conn, machine_id, project_id)?;
    Ok(ReconcileOutcome::Reconciled)
}

/// The seeded system project ids (`CHECKOUT_FREE_PROJECT_IDS`, src/gobby/storage/projects.py
/// :20-31; gtasks mirrors them in crates/gtasks/src/git.rs:16, and gcode does not depend on
/// gtasks).
pub const CHECKOUT_FREE_PROJECT_IDS: [&str; 4] = [
    "00000000-0000-0000-0000-000000000000",
    "00000000-0000-0000-0000-000000000001",
    "00000000-0000-0000-0000-000000000002",
    "00000000-0000-0000-0000-000000060887",
];

/// What a purge of an orphaned project deleted (`purge_index_project`, projects.py:205-260).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PurgeCounts {
    pub files: i64,
    pub symbols: i64,
    pub calls: i64,
    pub content_chunks: i64,
    pub imports: i64,
    pub pins: u64,
    pub pin_gaps: u64,
}

/// `list_orphaned_index_projects` (projects.py:146-160): indexed projects no machine selects
/// and no registry row owns, on the whole hub, by `updated_at` then id.
pub fn orphaned_projects(conn: &mut Client) -> anyhow::Result<Vec<String>> {
    let _ = conn;
    todo!("4968")
}

/// `purge_index_project` (projects.py:205-260): delete the project row, its content by
/// cascade, and its overlay pins and pin gaps on every machine, in one transaction and only
/// while the project is still an orphan. `None` when it came back alive: nothing is deleted.
pub fn purge_orphan(conn: &mut Client, project_id: &str) -> anyhow::Result<Option<PurgeCounts>> {
    let _ = (conn, project_id);
    todo!("4968")
}

/// `graph_listing_maintenance_targets` (projects.py:99-111): every indexed project and every
/// soft-deleted registry project, less `active_local_ids`, by id.
pub fn graph_listing_targets(
    conn: &mut Client,
    active_local_ids: &[String],
) -> anyhow::Result<Vec<String>> {
    let _ = (conn, active_local_ids);
    todo!("4968")
}

/// `adopt_unknown_graph_projects` (projects.py:162-203): give each canonical-UUID graph
/// namespace that no indexed, selector or registry row knows a bare `code_indexed_projects`
/// row, and return the ids adopted. A non-canonical spelling is skipped. A registry holding
/// only the seeded system projects adopts nothing. Never writes a selector or registry row.
pub fn adopt_unknown_graph_projects(
    conn: &mut Client,
    project_ids: &[String],
) -> anyhow::Result<Vec<String>> {
    let _ = (conn, project_ids);
    todo!("4968")
}

/// `gcode graph clear --project-id` then `gcode vector clear --project-id`, in process: the
/// graph projection, then the vector sync stamps and the project's points, under the
/// exclusive project lock the commands take (dispatch.rs `GraphCommand::Clear`,
/// `VectorCommand::Clear`).
pub fn clear_projections(ctx: &Context) -> anyhow::Result<()> {
    with_exclusive_project_lock(ctx, || {
        crate::commands::graph::clear_project_graph(ctx)?;
        let mut lifecycle = crate::commands::vector::lifecycle_from_context(ctx)?;
        let mut conn = db::connect_readwrite(&ctx.database_url)?;
        db::reset_vectors_sync_for_project(&mut conn, &ctx.project_id)?;
        lifecycle.clear_project_vectors()?;
        Ok(())
    })
}

#[cfg(all(test, gcode_postgres_tests))]
mod tests;
