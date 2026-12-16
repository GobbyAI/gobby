//! The hub's read of base-merge authority (`base_merge_commits.py:84-110`): a session whose
//! enabled definition grants the merge, in a worktree registered for a task on the delivering
//! machine, may bring in the branch of that task's main checkout on the same machine.
//!
//! The delivering machine comes from the authenticated origin, never from event data. Only
//! hub rows are read here; the main checkout's git is read on the delivering machine.

use std::path::{Path, PathBuf};

use gobby_core::capabilities::MERGE_BASE_COMMITS;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::variables::effective_agent_role;
use gobby_tasks::git::require_root;
use gobby_templates::enabled_definition;
use uuid::Uuid;

/// The task's main checkout root on the origin machine, or `None` when any fact is unproven.
/// `hub_machine` names this hub's own machine for a local delivery.
pub(super) async fn main_checkout(
    pool: &Pool,
    hub_machine: Option<Uuid>,
    session_id: Uuid,
    project_id: Uuid,
    checkout_root: &Path,
    origin: EpochScope,
) -> Option<PathBuf> {
    let machine = match origin {
        EpochScope::Local => hub_machine?,
        EpochScope::Remote(machine) => machine,
    };
    let Ok(Some(Some(role))) = effective_agent_role(pool, session_id, Some(project_id)).await
    else {
        return None;
    };
    let role = role.as_str().filter(|role| !role.is_empty())?;
    let definition = enabled_definition(pool, role, project_id).await.ok()??;
    if !definition.holds(MERGE_BASE_COMMITS) {
        return None;
    }
    let client = pool.get().await.ok()?;
    let machine = machine.to_string();
    // The root is the delivering machine's own spelling; the hub never resolves it.
    let task_project: String = client
        .query_opt(
            "SELECT tasks.project_id::text FROM worktrees
             JOIN tasks ON tasks.id = worktrees.task_id
             WHERE worktrees.machine_id::text = $1 AND worktrees.worktree_path = $2",
            &[&machine, &checkout_root.to_str()?],
        )
        .await
        .ok()??
        .try_get(0)
        .ok()?;
    let root = require_root(&client, &task_project, &machine)
        .await
        .ok()?
        .ok()?;
    Some(PathBuf::from(root))
}
