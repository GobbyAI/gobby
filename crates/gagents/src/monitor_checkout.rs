use std::path::PathBuf;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_tasks::git::require_root_in;
use uuid::Uuid;

use crate::monitor_end::MonitorBinding;
use crate::runs::RunReadError;

/// A checkpoint source selected from current hub state. The launcher must still hold and
/// verify the checkout and Git metadata before running Git.
pub struct MonitorCheckout {
    pub path: PathBuf,
    pub project_id: Uuid,
    pub task_id: Uuid,
    pub child_session_id: Option<Uuid>,
}

/// Select the checkout referenced by a task-bound run, with the child's registered project
/// checkout as the fallback. Mutable attribution on the checkout does not select the root.
pub async fn monitor_checkout(
    pool: &Pool,
    run_id: Uuid,
    binding: &MonitorBinding,
) -> Result<Option<MonitorCheckout>, RunReadError> {
    let checkout = pool.read_snapshot(async |tx| {
        let Some(row) = tx
            .query_opt(
                "SELECT run.task_id, pane.project_id, checkout.path,
                        checkout.machine_id AS checkout_machine,
                        checkout.project_id AS checkout_project,
                        child.agent_run_id IS NOT DISTINCT FROM run.id AS child_owns_run
                   FROM agent_runs run
                   JOIN terminals pane ON pane.id = run.terminal_id
                   LEFT JOIN sessions child ON child.id = run.child_session_id
                   LEFT JOIN LATERAL (
                       SELECT path, machine_id, project_id FROM (
                           SELECT worktree_path AS path, machine_id, project_id, 1 AS priority
                             FROM worktrees WHERE id = run.worktree_id AND worktree_path <> ''
                           UNION ALL
                           SELECT clone_path AS path, machine_id, project_id, 2 AS priority
                             FROM clones WHERE id = run.clone_id AND clone_path <> ''
                       ) linked ORDER BY priority LIMIT 1
                   ) checkout ON true
                  WHERE run.id = $1 AND run.machine_id = $2 AND run.task_id IS NOT NULL
                    AND pane.id = $3 AND pane.attempt_generation = $4
                    AND run.started_at IS NOT DISTINCT FROM $5
                    AND run.child_session_id IS NOT DISTINCT FROM $6
                    AND run.status IN ('pending', 'running') AND run.pending_terminal_action IS NULL
                    AND (run.resume_metadata_json -> 'reconciliation_pending') IS DISTINCT FROM 'true'::jsonb
                    AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_resume_phase', '')
                        NOT IN ('prepared', 'launch_requested', 'runtime_persisted')
                    AND pane.machine_id = run.machine_id AND pane.agent_run_id = run.id
                    AND pane.state IN ('pending', 'live')
                    AND (run.child_session_id IS NULL OR
                         (child.machine_id = run.machine_id AND child.project_id = pane.project_id))",
                &[
                    &run_id,
                    &binding.machine_id,
                    &binding.terminal.terminal_id,
                    &binding.terminal.attempt_generation,
                    &binding.started_at,
                    &binding.child_session_id,
                ],
            )
            .await?
        else {
            return Ok(None);
        };
        let project_id: Uuid = row.try_get("project_id")?;
        let path = if let Some(path) = row.try_get::<_, Option<String>>("path")? {
            let machine: Option<Uuid> = row.try_get("checkout_machine")?;
            let project: Option<Uuid> = row.try_get("checkout_project")?;
            if machine != Some(binding.machine_id) || project != Some(project_id) {
                tracing::warn!(%run_id, "monitor checkpoint checkout machine or project mismatch");
                return Ok(None);
            }
            path
        } else if row.try_get::<_, bool>("child_owns_run")? {
            let Ok(path) = require_root_in(
                tx,
                &project_id.to_string(),
                &binding.machine_id.to_string(),
            )
            .await?
            else {
                return Ok(None);
            };
            path
        } else {
            return Ok(None);
        };
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            tracing::warn!(%run_id, "monitor checkpoint checkout root is not absolute");
            return Ok(None);
        }
        Ok::<_, TransactionError>(Some(MonitorCheckout {
            path,
            project_id,
            task_id: row.try_get("task_id")?,
            child_session_id: binding.child_session_id,
        }))
    })
    .await?;
    Ok(checkout)
}
