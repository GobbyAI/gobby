use std::path::Path;

use anyhow::Result;
use gobby_core::postgres_pool::Pool;

use uuid::Uuid;

pub type CheckpointError = anyhow::Error;

#[derive(Debug)]
pub struct LoopCheckpoint {
    pub ref_name: String,
    pub files_changed: u64,
}

pub async fn checkpoint_agent_work(
    _pool: &Pool,
    _cwd: Option<&Path>,
    _task_id: Option<Uuid>,
    _session_id: Option<Uuid>,
    _run_id: Uuid,
) -> Result<Option<LoopCheckpoint>, CheckpointError> {
    Ok(None)
}

struct CheckpointCommit {
    commit_sha: String,
    parent_sha: String,
    files_changed: u64,
    message: String,
}

fn create_git_commit(
    _cwd: &Path,
    _task_id: Uuid,
    _run_id: Uuid,
) -> Result<Option<CheckpointCommit>> {
    Ok(None)
}

fn publish_git_ref(
    _cwd: &Path,
    _task_id: Uuid,
    _sequence: i64,
    _commit_sha: &str,
) -> Result<String> {
    anyhow::bail!("checkpoint ref publication is not implemented")
}

#[path = "loop_checkpoint/tests.rs"]
mod tests;
