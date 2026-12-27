//! Branch changes for an admitted machine-local project checkout.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_core::git_child::{GitExit, GitOutput};
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::GitVerificationError;
use super::repository::Repository;

mod ref_lock;
#[cfg(test)]
mod tests;
use ref_lock::{RELEASE_GRACE, RefLock};

const TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) enum SwitchOutcome {
    Missing,
    Conflict(String),
    Switched,
}

#[derive(Debug, PartialEq, Eq)]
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
    pool: Arc<Pool>,
    machine: Uuid,
    project: Uuid,
    root: &Path,
    branch: &str,
) -> Result<SwitchOutcome, SwitchError> {
    let fence = pool.capture_fence();
    if !fence.is_current_for(&pool) {
        return Err(SwitchError::Authority);
    }
    let deadline = Instant::now() + TIMEOUT;
    let work = CheckoutSwitch {
        pool,
        fence,
        machine,
        project,
        root: root.to_owned(),
        branch: branch.to_owned(),
        deadline,
    };
    run_owned(deadline, move |mut cancelled, started| async move {
        work.run(&mut cancelled, &started).await
    })
    .await
}

async fn run_owned<F, Fut>(deadline: Instant, run: F) -> SwitchResult
where
    F: FnOnce(oneshot::Receiver<()>, Arc<AtomicBool>) -> Fut,
    Fut: Future<Output = SwitchResult> + Send + 'static,
{
    let started = Arc::new(AtomicBool::new(false));
    let (client, cancelled) = oneshot::channel();
    // A dropped client closes the cancellation channel but leaves the worker in charge
    // of settling the child and releasing its locks.
    let worker = tokio::spawn(run(cancelled, Arc::clone(&started)));
    let response = timeout_at(deadline + RELEASE_GRACE, worker).await;
    drop(client);
    match response {
        Ok(Ok(result)) => result,
        _ if started.load(Ordering::Acquire) => Err(SwitchError::Unsettled),
        Err(_) => Err(SwitchError::TimedOut),
        Ok(Err(_)) => Err(SwitchError::Refused),
    }
}

struct CheckoutSwitch {
    pool: Arc<Pool>,
    fence: FenceCapture,
    machine: Uuid,
    project: Uuid,
    root: PathBuf,
    branch: String,
    deadline: Instant,
}

type SwitchResult = Result<SwitchOutcome, SwitchError>;

impl CheckoutSwitch {
    async fn run(
        &self,
        cancelled: &mut oneshot::Receiver<()>,
        started: &AtomicBool,
    ) -> SwitchResult {
        let root_text = self.root.to_str().ok_or(SwitchError::Refused)?;
        let repo = Repository::open(
            &self.root,
            self.deadline.saturating_duration_since(Instant::now()),
        )
        .await?;
        let result = self
            .fence
            .clone()
            .scope(
                self.pool
                    .fenced_transaction_until(self.deadline, None, async |tx| {
                        self.change(tx, root_text, &repo, cancelled, started).await
                    }),
            )
            .await;
        if started.load(Ordering::Acquire)
            && (!self.fence.is_current_for(&self.pool)
                || repo.current().is_err()
                || result.is_err())
        {
            return Err(SwitchError::Unsettled);
        }
        result
    }

    async fn change(
        &self,
        tx: &Transaction<'_>,
        root: &str,
        repo: &Repository,
        cancelled: &mut oneshot::Receiver<()>,
        started: &AtomicBool,
    ) -> SwitchResult {
        lock_checkout(tx, self.machine, self.project, root).await?;
        let reference = format!("refs/heads/{}", self.branch);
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
        require_files_backend(repo).await?;
        let mut target_lock = RefLock::prepare(repo, &reference, &target, self.deadline).await?;
        let outcome = async {
            let symref = repo
                .run(&["symbolic-ref", "--quiet", "--no-recurse", "--", &reference])
                .await?;
            if symref.status != GitExit::Code(1) || repo.oid(&revision).await? != target {
                return Err(SwitchError::Refused);
            }
            // The checked ref and registration row stay held through the switch.
            lock_checkout(tx, self.machine, self.project, root).await?;
            if Instant::now() >= self.deadline {
                return Err(SwitchError::TimedOut);
            }
            if !target_lock.is_held() {
                return Err(SwitchError::Refused);
            }
            if client_disconnected(cancelled) || !self.fence.is_current_for(&self.pool) {
                return Err(SwitchError::Authority);
            }
            started.store(true, Ordering::Release);
            let output = repo
                .run(&["switch", "--no-guess", "--", &self.branch])
                .await?;
            if !self.fence.is_current_for(&self.pool) || !target_lock.is_held() {
                return Err(SwitchError::Unsettled);
            }
            match output.status {
                GitExit::Code(0)
                    if repo.branch().await? == self.branch && repo.oid("HEAD").await? == target =>
                {
                    Ok(SwitchOutcome::Switched)
                }
                GitExit::Code(0) | GitExit::Signaled => Err(SwitchError::Unsettled),
                GitExit::Code(_) => Ok(SwitchOutcome::Conflict(conflict_detail(
                    &output,
                    &self.branch,
                ))),
            }
        }
        .await;
        if !target_lock.release().await?.success() {
            return Err(SwitchError::Unsettled);
        }
        outcome
    }
}

fn client_disconnected(cancelled: &mut oneshot::Receiver<()>) -> bool {
    matches!(
        cancelled.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    )
}

async fn require_files_backend(repo: &Repository) -> Result<(), SwitchError> {
    let storage = repo
        .run(&[
            "config",
            "--local",
            "--no-includes",
            "--get-all",
            "extensions.refStorage",
        ])
        .await?;
    match storage.status {
        GitExit::Code(0) if storage.stdout == b"files\n" => Ok(()),
        GitExit::Code(1) if storage.stdout.is_empty() && storage.stderr.is_empty() => Ok(()),
        _ => Err(SwitchError::Refused),
    }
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
        let mut end = detail.len().min(DETAIL_LIMIT);
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        let detail = detail[..end].trim();
        if !detail.is_empty() {
            return detail.to_owned();
        }
    }
    format!("Failed to switch branch: {branch}")
}
