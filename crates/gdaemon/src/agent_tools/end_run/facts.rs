//! Persisted exit facts for the end-agent adapter.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_agents::ending_violation_count;
use gobby_agents::runs::AgentRunRow;
use gobby_agents::runs::completion::ExitFacts;
use gobby_agents::self_end::EndFacts;
use gobby_agents::termination::SandboxViolations;
use gobby_core::git_checkout::Checkout;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::front_door::hook_execution::lanes::LaneHandles;

/// The deadline of the exit status read, the one Python's worktree status gives each command.
const STATUS_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Facts {
    variables: Value,
    dirty_paths: Option<Vec<String>>,
    counters: [i32; 2],
    sandbox_violations: Option<SandboxViolations>,
}

impl Facts {
    pub(super) fn as_ref(&self) -> EndFacts<'_> {
        EndFacts {
            exit: ExitFacts {
                blocker_handed_off: self.variables["blocker_handed_off"] == json!(true),
                early_exit_step: self.variables["_agent_early_exit_step"].as_str(),
                signoff: self.variables["adversary_verdict"].as_str(),
                dirty_paths: self.dirty_paths.as_deref(),
            },
            close_details: None,
            counters: self.counters,
            sandbox_violations: self.sandbox_violations,
        }
    }
}

pub(super) async fn collect(pool: &Pool, handles: &LaneHandles, run: &AgentRunRow) -> Facts {
    let mut facts = Facts {
        variables: Value::Null,
        dirty_paths: None,
        counters: [
            i32::try_from(run.tool_calls_count).unwrap_or(i32::MAX),
            i32::try_from(run.turns_used).unwrap_or(i32::MAX),
        ],
        sandbox_violations: None,
    };
    if run.machine_id != handles.hub {
        return facts;
    }
    if let Some((variables, root)) = checkout_scope(pool, run).await {
        facts.dirty_paths = match (run.task_id, root) {
            (Some(task), Some(root)) => dirty_paths(&root, &variables, task, run).await,
            _ => Some(Vec::new()),
        };
        facts.variables = variables;
    }
    let home = handles.home.clone();
    let sandbox = run.resume_metadata_json.clone();
    facts.sandbox_violations =
        tokio::task::spawn_blocking(move || ending_violation_count(&home, sandbox.as_ref()))
            .await
            .ok()
            .flatten();
    facts
}

async fn checkout_scope(pool: &Pool, run: &AgentRunRow) -> Option<(Value, Option<PathBuf>)> {
    let session = run.child_session_id?;
    let client = pool.get().await.ok()?;
    let row = client
        .query_opt(
            "SELECT s.project_id, v.variables
             FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id
             WHERE s.id = $1 AND s.machine_id = $2",
            &[&session, &run.machine_id],
        )
        .await
        .ok()??;
    let project: Uuid = row.get(0);
    let variables = row.get::<_, Option<Value>>(1).unwrap_or(Value::Null);
    let root = checkout_root(&client, project, run).await;
    Some((variables, root.map(PathBuf::from)))
}

async fn checkout_root(client: &Client, project: Uuid, run: &AgentRunRow) -> Option<String> {
    let (id, query) = match (run.worktree_id, run.clone_id) {
        (Some(id), _) => (
            id,
            "SELECT worktree_path FROM worktrees
             WHERE id = $1 AND machine_id = $2 AND project_id = $3",
        ),
        (None, Some(id)) => (
            id,
            "SELECT clone_path FROM clones
             WHERE id = $1 AND machine_id = $2 AND project_id = $3",
        ),
        (None, None) => {
            return gobby_tasks::git::require_root(
                client,
                &project.to_string(),
                &run.machine_id.to_string(),
            )
            .await
            .ok()?
            .ok();
        }
    };
    client
        .query_opt(query, &[&id, &run.machine_id, &project])
        .await
        .ok()?
        .map(|row| row.get(0))
}

async fn dirty_paths(
    root: &Path,
    variables: &Value,
    task: Uuid,
    run: &AgentRunRow,
) -> Option<Vec<String>> {
    let task = task.to_string();
    let root = tokio::fs::canonicalize(root).await.ok()?;
    let key = root.to_str()?;
    let mut attributed = path_set(&variables["task_edited_file_checkouts"][&task][key]);
    if attributed.is_empty() {
        attributed = path_set(&variables["task_edited_files"][&task]);
    }
    if attributed.is_empty() && run.worktree_id.is_none() && run.clone_id.is_none() {
        return Some(Vec::new());
    }
    let checkout = Checkout::open(&root).await.ok()?;
    let (_, mut dirty) = checkout.dirty_paths(STATUS_TIMEOUT).await.ok()?;
    if !attributed.is_empty() && !attributed.contains(".") {
        dirty.retain(|path| {
            attributed
                .iter()
                .any(|owned| Path::new(path).starts_with(owned))
        });
    }
    dirty.sort_unstable();
    Some(dirty)
}

fn path_set(value: &Value) -> BTreeSet<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}
