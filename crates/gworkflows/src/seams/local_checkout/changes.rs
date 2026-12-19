//! Which files of a checkout on the hub's disk changed, answered through a private copy of its
//! Git metadata. A checkout that cannot be copied has no answer.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gobby_core::git_checkout::{ChangedPath, Checkout, Unavailable};
use gobby_core::git_child::{GitChildError, GitExit, GitOutput, run_git_without_fetching};

use super::probes;
use crate::engine::CheckoutChanges;

/// The most time one answer takes, however late its deadline is.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Answers `changes` for the checkout that holds `cwd`, in the form of
/// [`crate::engine::git_changed_paths`]. The paths of [`CheckoutChanges::Status`] need `cwd` to be
/// the checkout root.
pub async fn local_changed_paths(
    cwd: &str,
    changes: CheckoutChanges<'_>,
    deadline: Instant,
) -> Result<GitOutput, GitChildError> {
    let deadline = deadline.min(Instant::now() + TIMEOUT);
    within(deadline, async {
        let (cwd, root) = locate(cwd.into()).await?;
        let checkout = Checkout::open(&root).await.map_err(unavailable)?;
        match changes {
            CheckoutChanges::Status(paths) => {
                if !paths.is_empty() && cwd != root {
                    return Err(GitChildError::SpawnFailed);
                }
                let changed = checkout.changed_paths(true, paths).await;
                let mut records = Vec::new();
                for change in changed.map_err(unavailable)? {
                    records.extend([change.index, change.worktree, b' ']);
                    records.extend(change.path);
                    records.push(0);
                }
                Ok(answer(records))
            }
            CheckoutChanges::AgainstHead => {
                let changed = checkout.changed_paths(false, &[]).await;
                Ok(names(changed.map_err(unavailable)?))
            }
            CheckoutChanges::Unstaged(pathspecs) => {
                let mut changed = checkout
                    .changed_paths(false, &[])
                    .await
                    .map_err(unavailable)?;
                changed.retain(|change| change.worktree != b' ');
                if !pathspecs.is_empty() {
                    let matching = matching_files(cwd, pathspecs, deadline).await?;
                    if matching.status != GitExit::Code(0) {
                        return Ok(matching);
                    }
                    let matching: std::collections::HashSet<_> =
                        matching.stdout.split(|&byte| byte == 0).collect();
                    changed.retain(|change| matching.contains(&*change.path));
                }
                Ok(names(changed))
            }
        }
    })
    .await
}

/// The NUL-terminated names of the paths a Git operation left conflicted in the checkout that
/// holds `cwd`.
pub async fn local_conflicted_paths(
    cwd: &str,
    deadline: Instant,
) -> Result<GitOutput, GitChildError> {
    within(deadline.min(Instant::now() + TIMEOUT), async {
        let (_, root) = locate(cwd.into()).await?;
        let checkout = Checkout::open(&root).await.map_err(unavailable)?;
        let paths = checkout.conflicted_paths().await.map_err(unavailable)?;
        Ok(answer(terminated(paths)))
    })
    .await
}

/// Waits for `read` on a thread of its own, so a caller on a runtime worker can wait too.
pub(in crate::seams) fn wait(
    read: impl Future<Output = Result<GitOutput, GitChildError>> + Send,
) -> Result<GitOutput, GitChildError> {
    std::thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| GitChildError::SpawnFailed)?;
            let answer = runtime.block_on(read);
            // A copy that outlived its time limit finishes on its own.
            runtime.shutdown_background();
            answer
        });
        reader.join().unwrap_or(Err(GitChildError::SpawnFailed))
    })
}

async fn within(
    deadline: Instant,
    read: impl Future<Output = Result<GitOutput, GitChildError>>,
) -> Result<GitOutput, GitChildError> {
    if deadline <= Instant::now() {
        return Err(GitChildError::TimedOut);
    }
    tokio::time::timeout_at(deadline.into(), read)
        .await
        .unwrap_or(Err(GitChildError::TimedOut))
}

/// The resolved `cwd` and the root of its checkout.
async fn locate(cwd: PathBuf) -> Result<(PathBuf, PathBuf), GitChildError> {
    if !cwd.is_absolute() {
        return Err(GitChildError::SpawnFailed);
    }
    blocking(move || {
        let cwd = cwd.canonicalize().map_err(|_| GitChildError::SpawnFailed)?;
        let root = probes::checkout_root(&cwd).ok_or(GitChildError::SpawnFailed)?;
        Ok((cwd, root))
    })
    .await
}

/// The index paths that `git diff` in `cwd` would match against `pathspecs`.
async fn matching_files(
    cwd: PathBuf,
    pathspecs: &[&str],
    deadline: Instant,
) -> Result<GitOutput, GitChildError> {
    let mut args: Vec<_> = ["ls-files", "-z", "--full-name", "--"]
        .iter()
        .chain(pathspecs)
        .map(OsString::from)
        .collect();
    // With exclusions alone, `git diff` starts from the whole checkout and `ls-files` from `cwd`.
    if pathspecs.iter().all(|pathspec| excludes(pathspec)) {
        args.push(":/".into());
    }
    blocking(move || {
        let timeout = deadline.saturating_duration_since(Instant::now());
        run_git_without_fetching(&cwd, &args, None, timeout)
    })
    .await
}

/// Whether a pathspec carries Git's exclude magic, in its short or long form.
fn excludes(pathspec: &str) -> bool {
    let Some(magic) = pathspec.strip_prefix(':') else {
        return false;
    };
    match magic.strip_prefix('(') {
        Some(long) => long
            .split(')')
            .next()
            .is_some_and(|words| words.split(',').any(|word| word == "exclude")),
        None => magic
            .chars()
            .take_while(|c| "/!^".contains(*c))
            .any(|c| c != '/'),
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, GitChildError> + Send + 'static,
) -> Result<T, GitChildError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| GitChildError::SpawnFailed)?
}

fn unavailable(_: Unavailable) -> GitChildError {
    GitChildError::SpawnFailed
}

fn names(changed: Vec<ChangedPath>) -> GitOutput {
    answer(terminated(changed.into_iter().map(|change| change.path)))
}

fn terminated(paths: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    paths
        .into_iter()
        .flat_map(|path| path.into_iter().chain([0]))
        .collect()
}

fn answer(stdout: Vec<u8>) -> GitOutput {
    GitOutput {
        status: GitExit::Code(0),
        stdout,
        stderr: Vec::new(),
    }
}
