//! Branch changes for an admitted machine-local project checkout.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_core::git_child::{GitExit, GitOutput};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use tokio::time::Instant;
use uuid::Uuid;

use super::GitVerificationError;
use super::repository::Repository;

const TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) enum SwitchOutcome {
    Missing,
    Conflict(String),
    Switched,
}

pub(crate) enum SwitchError {
    Authority,
    Refused,
    TimedOut,
    Unsettled,
}

impl From<TransactionError> for SwitchError {
    fn from(error: TransactionError) -> Self {
        match error {
            TransactionError::DeadlinePassed => Self::TimedOut,
            _ => Self::Authority,
        }
    }
}

impl From<GitVerificationError> for SwitchError {
    fn from(error: GitVerificationError) -> Self {
        match error {
            GitVerificationError::TimedOut => Self::TimedOut,
            _ => Self::Refused,
        }
    }
}

pub(crate) async fn switch(
    pool: &Pool,
    machine: Uuid,
    project: Uuid,
    root: &Path,
    branch: &str,
) -> Result<SwitchOutcome, SwitchError> {
    let root_text = root.to_str().ok_or(SwitchError::Refused)?;
    let fence = pool.capture_fence();
    if !fence.is_current_for(pool) {
        return Err(SwitchError::Authority);
    }
    let deadline = Instant::now() + TIMEOUT;
    let repo = Repository::open(root, TIMEOUT).await?;
    let started = AtomicBool::new(false);
    let result = fence
        .clone()
        .scope(pool.fenced_transaction_until(deadline, None, async |tx| {
            lock_checkout(tx, machine, project, root_text).await?;
            let reference = format!("refs/heads/{branch}");
            let exists = repo
                .run(&["show-ref", "--verify", "--quiet", "--", &reference])
                .await?;
            match exists.status {
                GitExit::Code(0) => {}
                GitExit::Code(1) => return Ok(SwitchOutcome::Missing),
                _ => return Err(SwitchError::Refused),
            }

            let revision = format!("{reference}^{{commit}}");
            let target = repo.oid(&revision).await?;
            repo.preflight(&target).await?;
            if repo.oid(&revision).await? != target {
                return Err(SwitchError::Refused);
            }
            // Hold the checkout row and the shared deployment fence through the
            // switch. Revocation in this process can still occur during Git.
            lock_checkout(tx, machine, project, root_text).await?;
            if !fence.is_current_for(pool) {
                return Err(SwitchError::Authority);
            }
            started.store(true, Ordering::Relaxed);
            let switched = repo.run(&["switch", "--no-guess", "--", branch]).await;
            if !fence.is_current_for(pool) || repo.current().is_err() {
                return Err(SwitchError::Unsettled);
            }
            let output = switched?;
            match output.status {
                GitExit::Code(0) if repo.branch().await.as_deref() == Ok(branch) => {
                    Ok(SwitchOutcome::Switched)
                }
                GitExit::Code(0) | GitExit::Signaled => Err(SwitchError::Unsettled),
                GitExit::Code(_) => Ok(SwitchOutcome::Conflict(conflict_detail(&output, branch))),
            }
        }))
        .await;
    if started.load(Ordering::Relaxed)
        && (!fence.is_current_for(pool)
            || repo.current().is_err()
            || matches!(result, Err(SwitchError::Authority)))
    {
        return Err(SwitchError::Unsettled);
    }
    result
}

async fn lock_checkout(
    tx: &Transaction<'_>,
    machine: Uuid,
    project: Uuid,
    root: &str,
) -> Result<(), SwitchError> {
    let row = tx
        .query_opt(
            "SELECT 1 FROM project_checkouts c JOIN projects p ON p.id = c.project_id
             WHERE c.machine_id = $1 AND c.project_id = $2 AND c.root_path = $3
               AND p.deleted_at IS NULL FOR UPDATE OF c FOR SHARE OF p",
            &[&machine, &project, &root],
        )
        .await?;
    row.map(|_| ()).ok_or(SwitchError::Authority)
}

fn conflict_detail(output: &GitOutput, branch: &str) -> String {
    const DETAIL_LIMIT: usize = 3072;
    for bytes in [&output.stderr, &output.stdout] {
        let detail = String::from_utf8_lossy(&bytes[..bytes.len().min(DETAIL_LIMIT)]);
        let detail = detail[..detail.floor_char_boundary(DETAIL_LIMIT)].trim();
        if !detail.is_empty() {
            return detail.to_owned();
        }
    }
    format!("Failed to switch branch: {branch}")
}
