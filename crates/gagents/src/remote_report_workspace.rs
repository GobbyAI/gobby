//! Dormant persistence for node-reported workspaces.

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use uuid::Uuid;

const REPORTED_RUN: &str = "
    SELECT terminal.project_id, run.task_id, session.id AS session_id
    FROM terminals AS terminal
    JOIN agent_runs AS run ON run.id = terminal.agent_run_id
    LEFT JOIN sessions AS session
        ON session.id = run.child_session_id AND session.machine_id = terminal.machine_id
    WHERE terminal.id = $1 AND terminal.machine_id = $2 AND terminal.agent_run_id = $3
";

#[derive(Clone, Copy)]
pub enum WorkspaceMode {
    Worktree,
    Clone,
}

/// Validated workspace metadata supplied by the node report caller.
pub struct ReportedWorkspace<'a> {
    pub run_id: &'a str,
    pub terminal_id: &'a str,
    pub launched: bool,
    pub mode: WorkspaceMode,
    pub path: &'a str,
    pub branch_name: &'a str,
    pub base_branch: Option<&'a str>,
}

/// Record launched exits followed by live agents in one transaction. The caller
/// supplies the verified node machine and marks live agents as launched.
pub async fn record_remote_workspaces(
    pool: &Pool,
    machine: Uuid,
    entries: &[ReportedWorkspace<'_>],
) -> Result<(), TransactionError> {
    pool.transaction(None, async |tx| {
        for entry in entries.iter().filter(|entry| entry.launched) {
            record_workspace(tx, machine, entry).await?;
        }
        Ok(())
    })
    .await
}

async fn record_workspace(
    tx: &Transaction<'_>,
    machine: Uuid,
    entry: &ReportedWorkspace<'_>,
) -> Result<(), TransactionError> {
    let (Ok(run), Ok(terminal)) = (
        Uuid::parse_str(entry.run_id),
        Uuid::parse_str(entry.terminal_id),
    ) else {
        return Ok(());
    };
    let Some(owner) = tx
        .query_opt(REPORTED_RUN, &[&terminal, &machine, &run])
        .await?
    else {
        tracing::warn!(%machine, %terminal, %run, "Skipping workspace for an unmatched reported terminal");
        return Ok(());
    };
    let (table, path_column) = match entry.mode {
        WorkspaceMode::Worktree => ("worktrees", "worktree_path"),
        WorkspaceMode::Clone => ("clones", "clone_path"),
    };
    // Refresh the existing path first. A worktree's branch can conflict with
    // another row even when the machine's path is available.
    let refresh = format!(
        "UPDATE {table} SET updated_at = clock_timestamp()
         WHERE machine_id = $1 AND {path_column} = $2"
    );
    if tx.execute(&refresh, &[&machine, &entry.path]).await? != 0 {
        return Ok(());
    }
    let project: Uuid = owner.try_get("project_id")?;
    let task: Option<Uuid> = owner.try_get("task_id")?;
    let session: Option<Uuid> = owner.try_get("session_id")?;
    let insert = format!(
        "INSERT INTO {table}
            (id, project_id, machine_id, task_id, branch_name, {path_column},
             base_branch, agent_session_id, status, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'active', clock_timestamp())
         ON CONFLICT DO NOTHING"
    );
    tx.execute(
        &insert,
        &[
            &Uuid::new_v4(),
            &project,
            &machine,
            &task,
            &entry.branch_name,
            &entry.path,
            &entry.base_branch,
            &session,
        ],
    )
    .await?;
    Ok(())
}
