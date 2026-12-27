//! Shared operator and scheduled entry points for a hub prune pass.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use gobby_core::config::{FalkorConfig, IndexingConfig, QdrantConfig};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::write_fence::{WriteFence, sync};
use postgres::{Client, Transaction};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::commands::status::prune_project_unattended;
use crate::config::{Context, FALKORDB_GRAPH_NAME, ProjectIndexScope};
use crate::index_lock::{self, IndexLockPolicy, IndexLockResult, LockDiagnostics, LockWaitTimeout};
use crate::{db, schema};

pub use crate::daemon::GlobalPruneOutcome;

mod reconcile;
#[cfg(all(test, gcode_postgres_tests))]
mod tests;
mod vectors;

use vectors::{Registry, Target};

static GLOBAL_PRUNE: Mutex<()> = Mutex::new(());
// Match the Python maintenance limits for project contention, work, and sync retries.
const FORCED_LOCK_WAIT: Duration = Duration::from_secs(5);
const PROJECT_WORK_BUDGET: Duration = Duration::from_secs(90);
const SYNC_FAILURE_COOLOFF_SECONDS: i32 = 300;

#[derive(Clone, Copy)]
pub enum PruneEntry {
    Skip,
    Wait,
}

/// The explicit installed hub identity and its published projection settings.
pub struct PruneHub<'a> {
    pub machine_id: &'a str,
    pub falkor: Option<FalkorConfig>,
    pub qdrant: Option<QdrantConfig>,
    pub indexing: IndexingConfig,
}

impl PruneHub<'_> {
    fn context(&self, database_url: &str, project: &Project) -> Context {
        let mut ctx = Context::for_machine(
            database_url,
            self.machine_id,
            &project.id.to_string(),
            project.root.clone(),
            ProjectIndexScope::Single,
        );
        ctx.falkordb = self
            .falkor
            .as_ref()
            .map(|config| crate::config::FalkorConfig {
                host: config.host.clone(),
                port: config.port,
                password: config.password.clone(),
                graph_name: FALKORDB_GRAPH_NAME.to_owned(),
            });
        ctx.qdrant = self.qdrant.clone();
        ctx.indexing = self.indexing.clone();
        ctx
    }
}

struct Project {
    id: Uuid,
    root: PathBuf,
}

/// Every lead to a project that may need cleanup: the machines' selectors, and the unconfirmed
/// vector deletes that outlive them. Another machine's lead counts only for a deleted project.
/// Binds `$1` machine, `$2` one project or null, and `$3` to include scheduled obligations.
const LEADS: &str = "SELECT DISTINCT ON (l.project_id) l.project_id, l.root_path,
        l.selected AND l.machine_id = $1 AS selected,
        p.deleted_at IS NOT NULL AS deleted, p.id IS NOT NULL AS registered
     FROM (
         SELECT machine_id, project_id, root_path, true AS selected
         FROM code_indexed_project_states
         UNION ALL
         SELECT machine_id, project_id, root_path, false
         FROM code_index_prune_dirty_projects
         WHERE $3::boolean AND starts_with(reason, 'vector_delete_unconfirmed:')
     ) l LEFT JOIN projects p ON p.id = l.project_id
     WHERE (l.machine_id = $1 OR p.deleted_at IS NOT NULL)
       AND ($2::uuid IS NULL OR l.project_id = $2)
     ORDER BY l.project_id, (l.machine_id = $1) DESC, l.selected DESC, l.machine_id";

#[derive(Clone, Copy)]
enum ProjectResult {
    Completed(&'static str),
    Skipped(&'static str),
}

struct PrunePolicy {
    retention_days: u32,
    lock: IndexLockPolicy,
}

/// Only a scheduled pass carries a lease. Operator calls already hold their own authority.
pub(crate) enum PruneGuard<'a> {
    Operator,
    Scheduled {
        fence: &'a WriteFence,
        should_stop: &'a mut dyn FnMut() -> bool,
    },
}

#[derive(Debug)]
struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("scheduled prune stopped")
    }
}

impl std::error::Error for Stopped {}

impl PruneGuard<'_> {
    fn check_stop(&mut self) -> anyhow::Result<()> {
        if let Self::Scheduled { should_stop, .. } = self
            && should_stop()
        {
            return Err(Stopped.into());
        }
        Ok(())
    }

    /// Release the transaction before starting a remote operation.
    pub(crate) fn before_remote(&mut self, conn: &mut Client) -> anyhow::Result<()> {
        if matches!(self, Self::Scheduled { .. }) {
            self.write(conn, |_| Ok(()))?;
        }
        Ok(())
    }

    pub(crate) fn write<T>(
        &mut self,
        conn: &mut Client,
        effect: impl FnOnce(&mut Transaction<'_>) -> Result<T, postgres::Error>,
    ) -> anyhow::Result<T> {
        self.check_stop()?;
        match self {
            Self::Scheduled { fence, .. } => Ok(sync::transaction(conn, fence, effect)?),
            Self::Operator => {
                let mut tx = conn.transaction()?;
                let result = effect(&mut tx)?;
                tx.commit()?;
                Ok(result)
            }
        }
    }

    pub(crate) fn interrupted(error: &anyhow::Error) -> bool {
        error.is::<Stopped>() || error.is::<sync::GuardedError>()
    }
}

/// Scheduled entry for the shared prune engine.
pub fn prune_scheduled(
    database_url: &str,
    hub: &PruneHub<'_>,
    retention_days: u32,
    fence: &WriteFence,
    mut should_stop: impl FnMut() -> bool,
) -> anyhow::Result<Option<GlobalPruneOutcome>> {
    let mut guard = PruneGuard::Scheduled {
        fence,
        should_stop: &mut should_stop,
    };
    match prune_pass(
        database_url,
        hub,
        retention_days,
        PruneEntry::Skip,
        true,
        &mut guard,
    ) {
        Err(error) if error.is::<Stopped>() => Ok(None),
        result => result,
    }
}

/// Run one prune pass. Only the scheduled `Skip` entry can return `None`.
pub fn prune_all(
    database_url: &str,
    hub: &PruneHub<'_>,
    retention_days: u32,
    entry: PruneEntry,
    force: bool,
) -> anyhow::Result<Option<GlobalPruneOutcome>> {
    prune_pass(
        database_url,
        hub,
        retention_days,
        entry,
        force,
        &mut PruneGuard::Operator,
    )
}

fn prune_pass(
    database_url: &str,
    hub: &PruneHub<'_>,
    retention_days: u32,
    entry: PruneEntry,
    force: bool,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<Option<GlobalPruneOutcome>> {
    let Some(_global) = enter(entry) else {
        return Ok(None);
    };
    guard.check_stop()?;
    let machine = db::id_param(hub.machine_id)?;
    let mut conn = connect_readwrite_without_grant(database_url)?;
    schema::validate_runtime_schema(&mut conn)?;
    guard.before_remote(&mut conn)?;
    let policy = PrunePolicy {
        retention_days,
        lock: if force {
            IndexLockPolicy::Wait {
                max_wait: FORCED_LOCK_WAIT,
            }
        } else {
            IndexLockPolicy::maintenance_try()
        },
    };
    let mut projects = snapshot_projects(
        &mut conn,
        machine,
        matches!(guard, PruneGuard::Scheduled { .. }),
    )?;
    let run_id = Uuid::new_v4().to_string();
    let mut outcome = GlobalPruneOutcome::default();
    for project in &mut projects {
        guard.check_stop()?;
        let result = prune_project(
            &mut conn,
            machine,
            project,
            hub,
            database_url,
            &policy,
            guard,
        );
        let id = project.id.to_string();
        let (status, reason) = match result {
            Ok(ProjectResult::Completed(reason)) => {
                outcome.completed.push(id);
                ("completed", reason)
            }
            Ok(ProjectResult::Skipped(reason)) => {
                outcome
                    .skipped
                    .push(json!({"project_id": id, "reason": reason}));
                ("skipped", reason)
            }
            Err(error) if PruneGuard::interrupted(&error) => return Err(error),
            Err(_) => {
                // Store a fixed reason. Remote errors can contain endpoints or other settings.
                if let Err(error) = mark_failed(&mut conn, machine, project, guard) {
                    if PruneGuard::interrupted(&error) {
                        return Err(error);
                    }
                    log::error!("code-index prune: unable to record retry for project {id}");
                }
                outcome
                    .failed
                    .push(json!({"project_id": id, "reason": format!("{id}:failed")}));
                ("failed", "operator_prune_failed")
            }
        };
        log::info!(
            "{}",
            json!({
                "event": "targeted_prune", "run_id": run_id, "project_id": project.id.to_string(),
                "root_path": project.root, "outcome": status, "reason": reason,
            })
        );
    }
    Ok(Some(outcome))
}

fn enter(entry: PruneEntry) -> Option<MutexGuard<'static, ()>> {
    match entry {
        PruneEntry::Wait => Some(
            GLOBAL_PRUNE
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        ),
        PruneEntry::Skip => match GLOBAL_PRUNE.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        },
    }
}

fn snapshot_projects(
    conn: &mut Client,
    machine: Uuid,
    scheduled: bool,
) -> anyhow::Result<Vec<Project>> {
    conn.query(LEADS, &[&machine, &None::<Uuid>, &scheduled])?
        .iter()
        .map(|row| {
            let root: String = row.try_get("root_path")?;
            Ok(Project {
                id: row.try_get("project_id")?,
                root: PathBuf::from(root),
            })
        })
        .collect()
}

fn prune_project(
    conn: &mut Client,
    machine: Uuid,
    project: &mut Project,
    hub: &PruneHub<'_>,
    database_url: &str,
    policy: &PrunePolicy,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<ProjectResult> {
    if project.root.as_os_str().is_empty() {
        return Ok(ProjectResult::Skipped("missing_root"));
    }
    let lock = match index_lock::lock_project_by_id(
        database_url,
        &project.id.to_string(),
        policy.lock,
        LockDiagnostics::Silent,
    ) {
        Ok(IndexLockResult::Acquired(lock)) => lock,
        Ok(IndexLockResult::Busy(_)) => return Ok(ProjectResult::Skipped("skipped_locked")),
        Err(error) if error.is::<LockWaitTimeout>() => {
            return Ok(ProjectResult::Skipped("skipped_locked"));
        }
        Err(error) => return Err(error),
    };
    let scheduled = matches!(guard, PruneGuard::Scheduled { .. });
    let Some(state) = conn.query_opt(LEADS, &[&machine, &Some(project.id), &scheduled])? else {
        return Ok(ProjectResult::Completed("reconciled"));
    };
    let root: String = state.try_get("root_path")?;
    project.root = PathBuf::from(root);
    if project.root.as_os_str().is_empty() {
        return Ok(ProjectResult::Skipped("missing_root"));
    }
    if !scheduled && has_pending_projection(conn, machine, project.id)? {
        return Ok(ProjectResult::Completed("deferred_pending_sync"));
    }
    let registry = if state.try_get::<_, bool>("registered")? {
        Some(state.try_get::<_, bool>("deleted")?)
    } else {
        None
    };
    let ctx = hub.context(database_url, project);
    let registry = match registry {
        None if project.root.is_dir()
            && gobby_core::project::code_index_id_for_root(&project.root) == ctx.project_id =>
        {
            return Ok(ProjectResult::Skipped("skipped_overlay"));
        }
        None => Registry::Unregistered,
        Some(true) => Registry::Deleted,
        Some(false) if !project.root.is_dir() || !root_matches(&project.root, &ctx.project_id) => {
            Registry::MissingCheckout
        }
        // Only an unconfirmed delete leads here, and a live checkout does not settle it.
        Some(false) if !state.try_get::<_, bool>("selected")? => {
            return Ok(ProjectResult::Skipped("unselected_checkout"));
        }
        Some(false) => {
            // Only a live checkout still gets the sync that settles its pending files.
            if scheduled && has_pending_projection(conn, machine, project.id)? {
                return Ok(ProjectResult::Completed("deferred_pending_sync"));
            }
            let result = prune_project_unattended(
                &ctx,
                policy.retention_days,
                Instant::now() + PROJECT_WORK_BUDGET,
                &lock,
                guard,
            );
            if let Err(error) = result {
                if PruneGuard::interrupted(&error) {
                    return Err(error);
                }
                guard.write(conn, |tx| {
                    tx.execute(
                        "UPDATE code_index_prune_dirty_projects SET attempts = attempts + 1,
                         last_error = 'project prune failed', updated_at = now()
                     WHERE machine_id = $1 AND project_id = $2",
                        &[&machine, &project.id],
                    )
                })?;
                return Err(error);
            }
            clear_dirty(conn, machine, project.id, guard)?;
            return Ok(ProjectResult::Completed("operator_global_prune"));
        }
    };
    let target = Target {
        machine,
        project: project.id,
        root: &project.root,
        registry,
    };
    if scheduled {
        reconcile::project(conn, &target, &ctx, guard)
    } else {
        reconcile::operator_project(conn, &target, &ctx)?;
        Ok(ProjectResult::Completed("reconciled"))
    }
}

fn root_matches(root: &Path, project: &str) -> bool {
    std::fs::read(root.join(".gobby/project.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|metadata| metadata["id"].as_str() == Some(project))
}

fn has_pending_projection(conn: &mut Client, machine: Uuid, project: Uuid) -> anyhow::Result<bool> {
    Ok(conn.query_one(
        "SELECT EXISTS (
             SELECT 1 FROM code_indexed_file_states s JOIN code_indexed_files f
               ON (f.project_id, f.file_path, f.content_hash) = (s.project_id, s.file_path, s.content_hash)
             WHERE s.machine_id = $1 AND s.project_id = $2 AND (
               (NOT f.graph_synced AND (f.graph_sync_attempted_at IS NULL OR f.graph_sync_attempted_at < now() - make_interval(secs => $3::int))) OR
               (NOT f.vectors_synced AND (f.vector_sync_attempted_at IS NULL OR f.vector_sync_attempted_at < now() - make_interval(secs => $3::int)))
             )
         )",
        &[&machine, &project, &SYNC_FAILURE_COOLOFF_SECONDS],
    )?.try_get(0)?)
}

/// Records a retry. An obligation keeps its reason, which names the unconfirmed attempt.
fn mark_failed(
    conn: &mut Client,
    machine: Uuid,
    project: &Project,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<()> {
    guard.write(conn, |tx| {
        tx.execute(
            "INSERT INTO code_index_prune_dirty_projects (machine_id, project_id, root_path, reason)
             VALUES ($1, $2, $3, 'operator_prune_failed')
             ON CONFLICT (machine_id, project_id) DO UPDATE
             SET root_path = excluded.root_path, updated_at = now(),
                 reason = CASE
                     WHEN starts_with(code_index_prune_dirty_projects.reason, 'vector_delete_unconfirmed:')
                     THEN code_index_prune_dirty_projects.reason
                     ELSE excluded.reason END",
            &[&machine, &project.id, &project.root.to_string_lossy()],
        )
    })?;
    Ok(())
}

/// Clears an ordinary retry. A live checkout's success says nothing about an unconfirmed delete.
fn clear_dirty(
    conn: &mut Client,
    machine: Uuid,
    project: Uuid,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<()> {
    guard.write(conn, |tx| {
        tx.execute(
            "DELETE FROM code_index_prune_dirty_projects WHERE machine_id = $1 AND project_id = $2
             AND NOT starts_with(reason, 'vector_delete_unconfirmed:')",
            &[&machine, &project],
        )
    })?;
    Ok(())
}
