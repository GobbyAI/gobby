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

use std::path::PathBuf;

use gobby_core::config::{FalkorConfig, QdrantConfig};
use gobby_core::degradation::ServiceState;
use postgres::{Client, GenericClient};

use crate::config::{Context, ProjectIndexScope};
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
    let error = exists.then(clear).and_then(Result::err);
    finish_reconcile(conn, machine_id, project_id, reason, error)
}

pub fn finish_reconcile(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
    reason: &str,
    error: Option<String>,
) -> anyhow::Result<ReconcileOutcome> {
    if let Some(error) = error {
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
    let rows = conn.query(
        &format!(
            "SELECT p.id::text FROM code_indexed_projects p
             WHERE {ORPHAN_PREDICATE}
             ORDER BY p.updated_at, p.id"
        ),
        &[],
    )?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// `_ORPHAN_PROJECT_PREDICATE` (projects.py:17-20) over `code_indexed_projects p`: no machine
/// selects the project and no registry row owns it.
const ORPHAN_PREDICATE: &str = "NOT EXISTS (
        SELECT 1 FROM code_indexed_project_states s WHERE s.project_id = p.id
    )
    AND NOT EXISTS (SELECT 1 FROM projects r WHERE r.id = p.id)";

/// `purge_index_project` (projects.py:205-260): delete the project row, its content by
/// cascade, and its overlay pins and pin gaps on every machine, in one transaction and only
/// while the project is still an orphan. `None` when it came back alive: nothing is deleted.
pub fn purge_orphan(
    conn: &mut impl GenericClient,
    project_id: &str,
) -> anyhow::Result<Option<PurgeCounts>> {
    let project = db::id_param(project_id)?;
    let mut tx = conn.transaction()?;
    let mut count = |table: &str| -> anyhow::Result<i64> {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE project_id = $1");
        Ok(tx.query_one(&sql, &[&project])?.get(0))
    };
    let mut counts = PurgeCounts {
        files: count("code_indexed_files")?,
        symbols: count("code_symbols")?,
        calls: count("code_calls")?,
        content_chunks: count("code_content_chunks")?,
        imports: count("code_imports")?,
        ..PurgeCounts::default()
    };
    let deleted = tx.execute(
        &format!("DELETE FROM code_indexed_projects p WHERE p.id = $1 AND {ORPHAN_PREDICATE}"),
        &[&project],
    )?;
    if deleted == 0 {
        // Alive again, or never indexed: nothing goes, the pins included.
        tx.rollback()?;
        return Ok(None);
    }
    counts.pins = tx.execute(
        "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1",
        &[&project],
    )?;
    counts.pin_gaps = tx.execute(
        "DELETE FROM code_overlay_pin_gaps WHERE overlay_project_id = $1",
        &[&project],
    )?;
    tx.commit()?;
    Ok(Some(counts))
}

/// `graph_listing_maintenance_targets` (projects.py:99-111): every indexed project and every
/// soft-deleted registry project, less `active_local_ids`, by id.
pub fn graph_listing_targets(
    conn: &mut Client,
    active_local_ids: &[String],
) -> anyhow::Result<Vec<String>> {
    let active = db::id_params(active_local_ids)?;
    let rows = conn.query(
        "SELECT id::text FROM (
             SELECT id FROM code_indexed_projects
             UNION
             SELECT id FROM projects WHERE deleted_at IS NOT NULL
         ) AS targets
         WHERE id <> ALL($1::uuid[])
         ORDER BY id",
        &[&active],
    )?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// `adopt_unknown_graph_projects` (projects.py:162-203): give each canonical-UUID graph
/// namespace that no indexed, selector or registry row knows a bare `code_indexed_projects`
/// row, and return the ids adopted. A non-canonical spelling is skipped. A registry holding
/// only the seeded system projects adopts nothing. Never writes a selector or registry row.
pub fn adopt_unknown_graph_projects(
    conn: &mut impl GenericClient,
    project_ids: &[String],
) -> anyhow::Result<Vec<String>> {
    let mut candidates: Vec<uuid::Uuid> = Vec::new();
    let mut skipped = 0_usize;
    for name in project_ids {
        // A non-canonical spelling would be cleared under its canonical id, miss the graph's
        // own nodes, and come back on the next listing.
        match uuid::Uuid::parse_str(name) {
            Ok(id) if id.hyphenated().to_string() == *name => {
                if !candidates.contains(&id) {
                    candidates.push(id);
                }
            }
            _ => skipped += 1,
        }
    }
    if skipped > 0 {
        // The names are graph data: counted, never echoed.
        log::warn!("Skipped {skipped} graph project id(s) that are not canonical UUIDs");
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let system = db::id_params(&CHECKOUT_FREE_PROJECT_IDS.map(str::to_owned))?;
    let rows = conn.query(
        "INSERT INTO code_indexed_projects (id)
         SELECT x FROM unnest($1::uuid[]) AS x
         WHERE EXISTS (SELECT 1 FROM projects p WHERE p.id <> ALL($2::uuid[]))
           AND NOT EXISTS (SELECT 1 FROM projects r WHERE r.id = x)
           AND NOT EXISTS (
               SELECT 1 FROM code_indexed_project_states s WHERE s.project_id = x
           )
         ON CONFLICT (id) DO NOTHING
         RETURNING id::text",
        &[&candidates, &system],
    )?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// `gcode graph clear --project-id` then `gcode vector clear --project-id`, in process: the
/// graph projection, then the vector sync stamps and the project's points, under the
/// exclusive project lock the commands take (dispatch.rs `GraphCommand::Clear`,
/// `VectorCommand::Clear`).
pub fn clear_projections(ctx: &Context) -> anyhow::Result<()> {
    with_exclusive_project_lock(ctx, || {
        ctx.admit_index_effect()?;
        crate::commands::graph::clear_project_graph(ctx)?;
        ctx.admit_index_effect()?;
        let store = crate::vector::code_symbols::store_from_context(ctx)?;
        let mut conn = db::connect_readwrite(&ctx.database_url)?;
        ctx.write_index(&mut conn, |tx| {
            db::reset_vectors_sync_for_project(tx, &ctx.project_id)
        })?;
        ctx.admit_index_effect()?;
        store.clear_project_vectors()?;
        Ok(())
    })
}

/// The installed hub identity and the published projection stores a scheduled clear
/// reaches, the clear's counterpart of `PruneHub`. Its `Debug` names no credential.
#[derive(Clone)]
pub struct ProjectionTargets {
    pub machine_id: String,
    pub falkor: Option<FalkorConfig>,
    pub qdrant: Option<QdrantConfig>,
}

impl std::fmt::Debug for ProjectionTargets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectionTargets")
            .field("machine_id", &self.machine_id)
            .field("falkor", &self.falkor.is_some())
            .field("qdrant", &self.qdrant.is_some())
            .finish()
    }
}

impl ProjectionTargets {
    /// The clear's context for `project_id`. Clearing vectors never embeds, so the context
    /// carries only the graph and Qdrant targets.
    fn context(&self, database_url: &str, project_id: &str) -> Context {
        let mut ctx = Context::for_machine(
            database_url,
            &self.machine_id,
            project_id,
            PathBuf::new(),
            ProjectIndexScope::Single,
        );
        ctx.falkordb = self
            .falkor
            .clone()
            .map(|falkor| crate::config::FalkorConfig {
                host: falkor.host,
                port: falkor.port,
                password: falkor.password,
                graph_name: crate::config::FALKORDB_GRAPH_NAME.to_owned(),
            });
        ctx.qdrant = self.qdrant.clone();
        ctx
    }
}

/// [`clear_projections`] for `project_id` against `targets`, the scheduled maintenance
/// clear.
pub fn clear_project_projections(
    database_url: &str,
    targets: &ProjectionTargets,
    project_id: &str,
) -> anyhow::Result<()> {
    clear_projections(&targets.context(database_url, project_id))
}

pub fn clear_project_projections_fenced(
    database_url: &str,
    targets: &ProjectionTargets,
    project_id: &str,
    lease: &db::IndexLease,
) -> anyhow::Result<()> {
    let mut context = targets.context(database_url, project_id);
    context.index_lease = Some(lease.clone());
    clear_projections(&context)
}

/// Every project namespace in `falkor`'s code-index graph, sorted: the daemon's own listing
/// when no launch was admitted for one (`list_graph_namespaces`, graph_namespaces.py:66-118).
/// A store without the graph has none, and the graph is not created. As in `gcode graph
/// projects`, a namespace that is not a string fails the listing; Python skipped it.
pub fn graph_namespaces(falkor: &FalkorConfig) -> anyhow::Result<Vec<String>> {
    let (namespaces, state) = gobby_core::falkor::with_graph(
        Some(falkor),
        crate::config::FALKORDB_GRAPH_NAME,
        Vec::new(),
        crate::commands::graph::read_existing_graph_project_ids,
    )?;
    anyhow::ensure!(
        state == ServiceState::Available,
        "the code-index graph store is unreachable"
    );
    Ok(namespaces)
}

#[cfg(all(test, gcode_postgres_tests))]
mod tests;

#[cfg(test)]
mod projection_targets_tests {
    use super::{FalkorConfig, ProjectionTargets, QdrantConfig};
    use crate::config::FALKORDB_GRAPH_NAME;

    fn targets() -> ProjectionTargets {
        ProjectionTargets {
            machine_id: "machine-1".to_owned(),
            falkor: Some(FalkorConfig {
                host: "falkor.internal".to_owned(),
                port: 6380,
                password: Some("falkor-pass-7731".to_owned()),
            }),
            qdrant: Some(QdrantConfig {
                url: Some("http://qdrant.internal:6333".to_owned()),
                api_key: Some("qdrant-key-7731".to_owned()),
            }),
        }
    }

    #[test]
    fn clear_context_reaches_both_projection_stores() {
        let ctx = targets().context("postgresql://hub/db", "project-1");

        assert_eq!(
            (ctx.machine_id.as_str(), ctx.project_id.as_str()),
            ("machine-1", "project-1")
        );
        assert_eq!(
            ctx.falkordb,
            Some(crate::config::FalkorConfig {
                host: "falkor.internal".to_owned(),
                port: 6380,
                password: Some("falkor-pass-7731".to_owned()),
                graph_name: FALKORDB_GRAPH_NAME.to_owned(),
            })
        );
        assert_eq!(ctx.qdrant, targets().qdrant);
    }

    #[test]
    fn targets_debug_names_no_credential() {
        let rendered = format!("{:?}", targets());

        assert!(rendered.contains("machine-1"));
        assert!(!rendered.contains("falkor-pass-7731"));
        assert!(!rendered.contains("qdrant-key-7731"));
    }
}
