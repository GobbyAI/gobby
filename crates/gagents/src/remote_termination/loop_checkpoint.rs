//! Git checkpoint before a run is ended for repeated loop prompts.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::{RemoteCheckpoint, record_checkpoint};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

pub type CheckpointError = anyhow::Error;

#[derive(Debug)]
pub struct LoopCheckpoint {
    pub ref_name: String,
    pub files_changed: u64,
}

struct CheckpointCommit {
    commit_sha: String,
    parent_sha: String,
    files_changed: u64,
    message: String,
}

/// Checkpoint the machine-qualified run checkout, if the run has a task and Git reports changes.
/// The caller logs any error and proceeds with termination.
pub async fn checkpoint_agent_work(
    pool: &Pool,
    cwd: Option<&Path>,
    task_id: Option<Uuid>,
    session_id: Option<Uuid>,
    run_id: Uuid,
) -> Result<Option<LoopCheckpoint>, CheckpointError> {
    let (Some(cwd), Some(task_id)) = (cwd.filter(|path| !path.as_os_str().is_empty()), task_id)
    else {
        return Ok(None);
    };
    let checkout = cwd.to_owned();
    let Some(checkpoint) =
        tokio::task::spawn_blocking(move || create_git_commit(&checkout, task_id, run_id))
            .await
            .context("join checkpoint Git worker")??
    else {
        return Ok(None);
    };

    let checkout = cwd.to_owned();
    pool.fenced_transaction(None, async move |tx| {
        let count: i64 = tx
            .query_one(
                "SELECT COUNT(*) FROM checkpoints WHERE task_id = $1",
                &[&task_id],
            )
            .await
            .context("count task checkpoints")?
            .try_get(0)
            .context("decode task checkpoint count")?;
        let (ref_name, checkpoint) = tokio::task::spawn_blocking(move || {
            let ref_name = publish_git_ref(&checkout, task_id, count + 1, &checkpoint.commit_sha)?;
            Ok::<_, CheckpointError>((ref_name, checkpoint))
        })
        .await
        .context("join checkpoint ref worker")??;
        record_checkpoint(
            tx,
            run_id,
            task_id,
            session_id,
            &RemoteCheckpoint {
                ref_name: &ref_name,
                commit_sha: &checkpoint.commit_sha,
                parent_sha: &checkpoint.parent_sha,
                files_changed: checkpoint.files_changed,
                message: &checkpoint.message,
            },
        )
        .await
        .context("record loop checkpoint")?;
        Ok(Some(LoopCheckpoint {
            ref_name,
            files_changed: checkpoint.files_changed,
        }))
    })
    .await
}

fn create_git_commit(cwd: &Path, task_id: Uuid, run_id: Uuid) -> Result<Option<CheckpointCommit>> {
    let status = git(cwd, &["status", "--porcelain"])?;
    let files_changed = u64::try_from(status.trim().lines().count())?;
    if files_changed == 0 {
        return Ok(None);
    }

    let original_index_tree = git_oid(cwd, &["write-tree"])?;
    let checkpoint = (|| {
        git(cwd, &["add", "-u"])?;
        let tree = git_oid(cwd, &["write-tree"])?;
        let parent_sha = git_oid(cwd, &["rev-parse", "HEAD"])?;
        let run = run_id.simple().to_string();
        let message = format!(
            "gobby: auto-checkpoint for task {task_id} (run {})",
            &run[..8]
        );
        let commit_sha = git_oid(
            cwd,
            &["commit-tree", &tree, "-p", &parent_sha, "-m", &message],
        )?;
        Ok(CheckpointCommit {
            commit_sha,
            parent_sha,
            files_changed,
            message,
        })
    })();

    // Restore divergent staged blobs even when a Git command fails after staging.
    if let Err(error) = git(cwd, &["read-tree", &original_index_tree]) {
        tracing::warn!(target: "gobby.agents", %run_id, %error, "failed to restore index after checkpoint");
    }
    checkpoint.map(Some)
}

fn publish_git_ref(cwd: &Path, task_id: Uuid, sequence: i64, commit_sha: &str) -> Result<String> {
    let ref_name = format!("refs/gobby/ckpt/{task_id}/{sequence}");
    git(cwd, &["update-ref", &ref_name, commit_sha])?;
    Ok(ref_name)
}

fn git_oid(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = git(cwd, args)?;
    let oid = output.trim();
    ensure!(
        !oid.is_empty(),
        "Git {} returned an empty object ID",
        args[0]
    );
    Ok(oid.to_owned())
}

fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let operation = args[0];
    let args: Vec<OsString> = args.iter().copied().map(OsString::from).collect();
    let output = run_git(cwd, &args, None, GIT_TIMEOUT)
        .with_context(|| format!("run Git {operation} for checkpoint"))?;
    ensure!(
        output.status == GitExit::Code(0),
        "Git {operation} failed ({:?})",
        output.status
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
#[path = "loop_checkpoint/tests.rs"]
mod tests;
