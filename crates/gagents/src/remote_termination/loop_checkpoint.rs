//! Git checkpoint before a run is ended for repeated loop prompts.

#![cfg(unix)]

use std::num::NonZeroU64;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use gobby_core::git_checkout::{CheckpointCommit, CheckpointRef, CheckpointView, HeldCheckoutGit};
use gobby_core::postgres_pool::Pool;
use tokio::task::block_in_place;
use uuid::Uuid;

use super::{RemoteCheckpoint, insert_checkpoint};

pub type CheckpointError = anyhow::Error;

#[derive(Debug)]
pub struct LoopCheckpoint {
    pub ref_name: String,
    pub files_changed: u64,
}

struct StagedCheckpoint {
    commit: CheckpointCommit,
    parent: CheckpointCommit,
    files_changed: u64,
    message: String,
}

/// Stage a checkpoint in the caller's private view, which owns the resulting objects.
async fn stage_held_checkpoint(
    view: &mut CheckpointView,
    task_id: Uuid,
    run_id: Uuid,
) -> Result<Option<StagedCheckpoint>> {
    let status = view.status().await.context("read held checkpoint status")?;
    let files_changed = count_status_entries(&status)?;
    if files_changed == 0 {
        return Ok(None);
    }
    view.write_tree()
        .await
        .context("snapshot held checkpoint index")?;
    view.stage_tracked()
        .await
        .context("stage tracked checkpoint paths")?;
    let tree = view
        .write_tree()
        .await
        .context("write held checkpoint tree")?;
    let parent = view
        .head()
        .await
        .context("resolve held checkpoint parent")?;
    let message = checkpoint_message(task_id, run_id);
    let commit = view
        .commit_tree(&tree, &parent, &message)
        .await
        .context("create private checkpoint commit")?;
    Ok(Some(StagedCheckpoint {
        commit,
        parent,
        files_changed,
        message,
    }))
}

fn count_status_entries(status: &[u8]) -> Result<u64> {
    let mut records = status.split_inclusive(|byte| *byte == 0);
    let mut count = 0;
    while let Some(record) = records.next() {
        let [index, worktree, b' ', path @ .., 0] = record else {
            anyhow::bail!("invalid checkpoint status record");
        };
        ensure!(!path.is_empty(), "empty checkpoint status path");
        if matches!(index, b'R' | b'C') || matches!(worktree, b'R' | b'C') {
            // Porcelain -z carries the source path in a separate record for renames and copies.
            ensure!(
                matches!(records.next(), Some([_, .., 0])),
                "missing checkpoint status source path"
            );
        }
        count += 1;
    }
    Ok(count)
}

/// Checkpoint a dirty checkout on the multithreaded runtime. The caller retains
/// its checkout write hold and protects the authoritative namespace and object
/// store for the entire call. The caller logs errors and proceeds with termination.
pub async fn checkpoint_held_agent_work(
    pool: &Pool,
    held: Option<&HeldCheckoutGit>,
    protected: &(dyn Fn(&Path) -> bool + Sync),
    task_id: Option<Uuid>,
    session_id: Option<Uuid>,
    run_id: Uuid,
) -> Result<Option<LoopCheckpoint>, CheckpointError> {
    let (Some(held), Some(task_id)) = (held, task_id) else {
        return Ok(None);
    };
    let mut view = CheckpointView::open(held)
        .await
        .context("open held checkpoint view")?;
    let Some(checkpoint) = stage_held_checkpoint(&mut view, task_id, run_id).await? else {
        return Ok(None);
    };

    pool.fenced_transaction(None, async |tx| {
        let lock_key = format!("loop_checkpoint:{task_id}");
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&lock_key],
        )
        .await
        .context("lock task checkpoint numbering")?;
        let count: i64 = tx
            .query_one(
                "SELECT COUNT(*) FROM checkpoints WHERE task_id = $1",
                &[&task_id],
            )
            .await
            .context("count task checkpoints")?
            .try_get(0)
            .context("decode task checkpoint count")?;
        let highest_ref =
            block_in_place(|| view.highest_checkpoint_sequence(held, task_id, protected))
                .context("read held checkpoint refs")?;
        // Publication can survive a lost database commit. Allocate past its ref on retry.
        let sequence = u64::try_from(count)
            .context("invalid task checkpoint count")?
            .max(highest_ref)
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .context("checkpoint sequence exhausted")?;
        let reference = CheckpointRef::new(task_id, sequence);
        let inserted = insert_checkpoint(
            tx,
            Uuid::new_v4(),
            run_id,
            task_id,
            session_id,
            &RemoteCheckpoint {
                ref_name: reference.as_str(),
                commit_sha: checkpoint.commit.as_str(),
                parent_sha: checkpoint.parent.as_str(),
                files_changed: checkpoint.files_changed,
                message: &checkpoint.message,
            },
        )
        .await
        .context("record loop checkpoint")?;
        ensure!(inserted == 1, "loop checkpoint row already exists");

        // Keep the borrowed write hold and the database lock through publication.
        block_in_place(|| {
            let imported = view
                .import_loose_objects(held, &checkpoint.commit)
                .context("import held checkpoint objects")?;
            view.create_checkpoint_ref(held, &imported, &reference, protected)
                .context("publish held checkpoint ref")
        })?;
        Ok(Some(LoopCheckpoint {
            ref_name: reference.as_str().to_owned(),
            files_changed: checkpoint.files_changed,
        }))
    })
    .await
}

fn checkpoint_message(task_id: Uuid, run_id: Uuid) -> String {
    let run = run_id.simple().to_string();
    format!(
        "gobby: auto-checkpoint for task {task_id} (run {})",
        &run[..8]
    )
}
#[cfg(test)]
#[path = "loop_checkpoint/tests.rs"]
mod tests;
