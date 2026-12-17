//! Dormant persistence for node-reported workspaces.

use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum WorkspaceMode {
    Worktree,
    Clone,
}

pub struct ReportedWorkspace<'a> {
    pub run_id: &'a str,
    pub terminal_id: &'a str,
    pub launched: bool,
    pub mode: WorkspaceMode,
    pub path: &'a str,
    pub branch_name: &'a str,
    pub base_branch: Option<&'a str>,
}

pub async fn record_remote_workspaces(
    _pool: &Pool,
    _machine: Uuid,
    _entries: &[ReportedWorkspace<'_>],
) -> Result<(), TransactionError> {
    Ok(())
}
