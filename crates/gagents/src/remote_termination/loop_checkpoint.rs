use std::path::Path;

use anyhow::Result;
use uuid::Uuid;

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
