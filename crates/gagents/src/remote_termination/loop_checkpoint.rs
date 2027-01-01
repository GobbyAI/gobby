//! Git checkpoint before a run is ended for repeated loop prompts.

use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::{RemoteCheckpoint, insert_checkpoint};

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

#[cfg(unix)]
struct StagedCheckpoint {
    commit: gobby_core::git_checkout::CheckpointCommit,
    parent: gobby_core::git_checkout::CheckpointCommit,
    files_changed: u64,
    message: String,
}

/// Stage a checkpoint in the caller's private view, which owns the resulting objects.
#[cfg(unix)]
async fn stage_held_checkpoint(
    view: &mut gobby_core::git_checkout::CheckpointView,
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

#[cfg(unix)]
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

#[cfg(unix)]
async fn checkpoint_held_agent_work(
    _pool: &Pool,
    _held: &gobby_core::git_checkout::HeldCheckoutGit,
    _protected: &(dyn Fn(&Path) -> bool + Sync),
    _task_id: Uuid,
    _session_id: Option<Uuid>,
    _run_id: Uuid,
) -> Result<Option<LoopCheckpoint>> {
    Ok(None)
}

/// Checkpoint a run with a task and dirty files in its authorized checkout root.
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
    let Some(checkpoint) = create_git_commit(cwd, task_id, run_id).await? else {
        return Ok(None);
    };
    persist_checkpoint(pool, cwd, task_id, session_id, run_id, &checkpoint)
        .await
        .map(Some)
}

async fn persist_checkpoint(
    pool: &Pool,
    cwd: &Path,
    task_id: Uuid,
    session_id: Option<Uuid>,
    run_id: Uuid,
    checkpoint: &CheckpointCommit,
) -> Result<LoopCheckpoint> {
    let git = checkpoint_git();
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
        let ref_prefix = format!("refs/gobby/ckpt/{task_id}");
        let refs = git_output(
            &git,
            cwd,
            &["for-each-ref", "--format=%(refname:lstrip=4)", &ref_prefix],
        )
        .await?;
        // A ref can survive a lost transaction after publication. Keep it recoverable
        // and allocate above it on retry, as the database may have missed that number.
        let highest_ref = String::from_utf8_lossy(&refs)
            .lines()
            .filter_map(|name| name.parse::<i64>().ok())
            .max()
            .unwrap_or(0);
        let sequence = count
            .max(highest_ref)
            .checked_add(1)
            .context("checkpoint sequence exhausted")?;
        let ref_name = format!("{ref_prefix}/{sequence}");
        let inserted = insert_checkpoint(
            tx,
            Uuid::new_v4(),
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
        ensure!(inserted == 1, "loop checkpoint row already exists");
        publish_git_ref(&git, cwd, &ref_name, &checkpoint.commit_sha).await?;
        Ok(LoopCheckpoint {
            ref_name,
            files_changed: checkpoint.files_changed,
        })
    })
    .await
}

async fn create_git_commit(
    cwd: &Path,
    task_id: Uuid,
    run_id: Uuid,
) -> Result<Option<CheckpointCommit>> {
    let runner = checkpoint_git();
    let index = git_output(
        &runner,
        cwd,
        &[
            "rev-parse",
            "--show-prefix",
            "--path-format=absolute",
            "--git-path",
            "index",
        ],
    )
    .await?;
    let index = index
        .strip_prefix(b"\n")
        .context("checkpoint path is outside the Git checkout root")?;
    let index = index
        .strip_suffix(b"\n")
        .context("Git did not return an index path")?;
    #[cfg(unix)]
    let index = Path::new(std::ffi::OsStr::from_bytes(index));
    #[cfg(not(unix))]
    let index = Path::new(std::str::from_utf8(index).context("decode Git index path")?);
    ensure!(index.is_absolute(), "Git returned a relative index path");
    let index = index.to_owned();
    let temp = tokio::task::spawn_blocking(move || snapshot_index(open_index(&index)?))
        .await
        .context("join index snapshot worker")??;
    let git = runner.with_index_file(&temp.path().join("index"));
    let status = git_output(&git, cwd, &["status", "--porcelain"]).await?;
    let files_changed = u64::try_from(String::from_utf8_lossy(&status).trim().lines().count())?;
    if files_changed == 0 {
        return Ok(None);
    }

    // As in Python, an index that cannot be written must fail before staging.
    git_oid(&git, cwd, &["write-tree"]).await?;
    git_output(&git, cwd, &["add", "-u"]).await?;
    let tree = git_oid(&git, cwd, &["write-tree"]).await?;
    let parent_sha = git_oid(&git, cwd, &["rev-parse", "HEAD"]).await?;
    let message = checkpoint_message(task_id, run_id);
    let commit_sha = git_oid(
        &git,
        cwd,
        &["commit-tree", &tree, "-p", &parent_sha, "-m", &message],
    )
    .await?;
    Ok(Some(CheckpointCommit {
        commit_sha,
        parent_sha,
        files_changed,
        message,
    }))
}

fn checkpoint_message(task_id: Uuid, run_id: Uuid) -> String {
    let run = run_id.simple().to_string();
    format!(
        "gobby: auto-checkpoint for task {task_id} (run {})",
        &run[..8]
    )
}

fn open_index(index: &Path) -> Result<Option<File>> {
    #[cfg(unix)]
    let opened = {
        use rustix::fs::{Mode, OFlags, open};

        open(
            index,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(std::io::Error::from)
    };
    #[cfg(not(unix))]
    let opened = File::open(index);
    match opened {
        Ok(source) => Ok(Some(source)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("open checkpoint index"),
    }
}

fn snapshot_index(source: Option<File>) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::fs::Permissions::from_mode(0o700));
    let temp = builder
        .tempdir()
        .context("create private checkpoint directory")?;
    let Some(mut source) = source else {
        return Ok(temp);
    };
    let metadata = source.metadata()?;
    ensure!(metadata.is_file(), "checkpoint index is not a regular file");
    let modified = metadata.modified()?;
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut copy = options.open(temp.path().join("index"))?;
    std::io::copy(&mut source, &mut copy).context("copy checkpoint index")?;
    // Preserve Git's detection of entries changed at the time the index was written.
    copy.set_modified(modified)
        .context("preserve checkpoint index mtime")?;
    Ok(temp)
}

async fn publish_git_ref(git: &DaemonGit, cwd: &Path, reference: &str, sha: &str) -> Result<()> {
    // An empty expected old value makes this a create-only Git ref update.
    git_output(git, cwd, &["update-ref", reference, sha, ""]).await?;
    Ok(())
}

async fn git_oid(git: &DaemonGit, cwd: &Path, args: &[&str]) -> Result<String> {
    let output = git_output(git, cwd, args).await?;
    let oid = std::str::from_utf8(&output)
        .context("decode Git object ID")?
        .trim();
    ensure!(
        !oid.is_empty(),
        "Git {} returned an empty object ID",
        args[0]
    );
    Ok(oid.to_owned())
}

fn checkpoint_git() -> DaemonGit {
    let environment = std::env::vars_os().filter(|(name, _)| {
        !name
            .as_encoded_bytes()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"GIT_"))
    });
    DaemonGit::with_environment(environment)
        .with_variables([("GIT_NO_LAZY_FETCH", "1"), ("GIT_TERMINAL_PROMPT", "0")])
}

async fn git_output(git: &DaemonGit, cwd: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let operation = args[0];
    match git
        .run(GitRequest::new(cwd, args.iter().copied(), GIT_TIMEOUT))
        .await
    {
        GitOutcome::Exited {
            code: 0, stdout, ..
        } => Ok(stdout),
        GitOutcome::Exited { code, .. } => bail!("Git {operation} failed (exit {code})"),
        GitOutcome::SpawnFailed(_) => bail!("Git {operation} could not start"),
        GitOutcome::TimedOut { .. } => bail!("Git {operation} timed out"),
    }
}

#[cfg(test)]
#[path = "loop_checkpoint/tests.rs"]
mod tests;
