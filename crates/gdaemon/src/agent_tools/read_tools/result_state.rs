//! Durable result inputs. Git inspection occurs after closing the read snapshot.

use std::{collections::BTreeSet, path::Path};

use gobby_core::{
    daemon_git::DaemonGit,
    postgres_pool::{Pool, TransactionError},
};
use gobby_workflows::engine::observers::normalize_task_checkout_root;
use serde_json::{Value, json};
use uuid::Uuid;

use super::uuid_of;

pub(super) async fn final_handoff(pool: &Pool, run_id: Uuid) -> Option<String> {
    let attempt = run_id.simple().to_string();
    let result = pool
        .read_snapshot(async |tx| {
            let row = tx
                .query_opt(
                    "SELECT h.rendered_markdown FROM session_handoffs h
             JOIN session_handoff_deliveries d ON d.handoff_id = h.id
             WHERE d.attempt_id = $1 AND d.boundary_kind = 'agent_end' LIMIT 1",
                    &[&attempt],
                )
                .await?;
            row.map(|row| row.try_get::<_, String>(0).map_err(TransactionError::from))
                .transpose()
        })
        .await;
    match result {
        Ok(report) => report,
        Err(error) => {
            tracing::warn!(%error, "agent final handoff could not be read");
            None
        }
    }
}

pub(super) async fn dirty_paths(pool: &Pool, run: &Value, machine: Option<Uuid>) -> Value {
    let Some(task) = run["task_id"].as_str().filter(|task| !task.is_empty()) else {
        return json!([]);
    };
    let Some(machine) = machine else {
        return json!([]);
    };
    let worktree = run["worktree_id"].as_str().filter(|id| !id.is_empty());
    let clone = run["clone_id"].as_str().filter(|id| !id.is_empty());
    let child = uuid_of(&run["child_session_id"]);
    let scoped = pool
        .read_snapshot(async |tx| -> Result<_, TransactionError> {
            let root = if let Some(worktree) = worktree {
                tx.query_opt(
                    "SELECT worktree_path FROM worktrees WHERE id::text = $1 AND machine_id = $2",
                    &[&worktree, &machine],
                )
                .await?
            } else if let Some(clone) = clone {
                tx.query_opt(
                    "SELECT clone_path FROM clones
                     WHERE id::text = $1 AND machine_id = $2 AND status <> 'cleanup'",
                    &[&clone, &machine],
                )
                .await?
            } else if let Some(child) = child {
                tx.query_opt(
                    "SELECT checkout.root_path FROM sessions s JOIN project_checkouts checkout
                   ON checkout.project_id = s.project_id AND checkout.machine_id = s.machine_id
                 WHERE s.id = $1 AND s.machine_id = $2",
                    &[&child, &machine],
                )
                .await?
            } else {
                None
            };
            let root: Option<String> = root.map(|row| row.try_get(0)).transpose()?.flatten();
            let variables = if let Some(child) = child {
                let row = tx
                    .query_opt(
                        "SELECT variables FROM session_variables WHERE session_id = $1",
                        &[&child],
                    )
                    .await?;
                row.map(|row| row.try_get(0))
                    .transpose()?
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            Ok(root.map(|root| (root, variables)))
        })
        .await;
    let (root, variables) = match scoped {
        Ok(Some((root, variables))) if !root.is_empty() => (root, variables),
        Ok(_) => return json!([]),
        Err(error) => {
            tracing::debug!(%error, "agent result checkout could not be resolved");
            return json!([]);
        }
    };
    let isolated = worktree.is_some() || clone.is_some();
    let task = task.to_owned();
    let scoped = tokio::task::spawn_blocking(move || {
        let mut paths = normalize_task_checkout_root(&root)
            .map_or_else(BTreeSet::new, |normalized| {
                entries(&variables["task_edited_file_checkouts"][&task][&normalized])
            });
        if paths.is_empty() {
            paths = entries(&variables["task_edited_files"][&task]);
        }
        if paths.is_empty() && isolated {
            paths.insert(".".into());
        }
        (root, paths)
    })
    .await;
    let Ok((root, paths)) = scoped else {
        return Value::Null;
    };
    if paths.is_empty() {
        return json!([]);
    }
    let dirty = gobby_tasks::close::dirty_paths(&DaemonGit::new(), Path::new(&root), &paths).await;
    json!(dirty)
}

fn entries(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect()
}
