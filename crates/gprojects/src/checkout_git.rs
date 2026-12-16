//! Runs Git in a checkout under a deadline, as `src/gobby/utils/daemon_git.py` does.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use axum::http::StatusCode;
use futures_util::future::try_join;
use gobby_core::admission::py_strip;
use gobby_core::checkout_paths::{PathError, Target};
use gobby_core::held_directory;
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, Stat, fstat, openat, statat};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;

use crate::user_document::{Refused, blocking};

const TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Where Git is looked for after the daemon's own `PATH`.
const FALLBACK_PATHS: [&str; 4] = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];

/// Runs `git` with `args` in the held directory `root`, whatever its name leads to by then. The
/// error is [`io::ErrorKind::TimedOut`] when it does not end in time. Git and its children are
/// killed then, and when the future is dropped.
pub(crate) async fn run(root: &OwnedFd, args: &[&str]) -> io::Result<Output> {
    let mut command = Command::new("git");
    command.args(args);
    run_command(root, command, TIMEOUT).await
}

async fn run_command(
    root: &OwnedFd,
    mut command: Command,
    timeout: Duration,
) -> io::Result<Output> {
    held_directory::start_in(command.as_std_mut(), root.try_clone()?);
    let mut child = command
        .env("PATH", search_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    // Declared after `child`, so the group is signalled while its leader is still unreaped.
    let mut group = Group(child.id().and_then(|id| Pid::from_raw(id.try_into().ok()?)));
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let finished = async {
        // The leader is reaped last: until then its id cannot name another group.
        let (stdout, stderr) = try_join(read(stdout), read(stderr)).await?;
        let status = child.wait().await?;
        io::Result::Ok(Output {
            status,
            stdout,
            stderr,
        })
    };
    let output = tokio::time::timeout(timeout, finished)
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
    group.0 = None;
    Ok(output)
}

/// The metadata Git may use with this held checkout, after verifying both sides of a gitfile.
struct Repository {
    root: OwnedFd,
    marker: Stat,
    git_dir: PathBuf,
    metadata: OwnedFd,
}

impl Repository {
    async fn verify(root: OwnedFd, unavailable: fn() -> Refused) -> Result<Self, Refused> {
        let (root, marker) = blocking(move || {
            let marker =
                statat(&root, ".git", AtFlags::SYMLINK_NOFOLLOW).map_err(|_| unavailable())?;
            if !matches!(
                FileType::from_raw_mode(marker.st_mode),
                FileType::Directory | FileType::RegularFile
            ) {
                return Err(unavailable());
            }
            Ok((root, marker))
        })
        .await?;
        let (top, git_dir) = try_join(
            probe(&root, "--show-toplevel"),
            probe(&root, "--absolute-git-dir"),
        )
        .await
        .map_err(|_| unavailable())?;
        blocking(move || {
            let top = openat(CWD, &top, DIR_FLAGS, Mode::empty()).map_err(|_| unavailable())?;
            let same_root = same_file(
                &fstat(&root).map_err(|_| unavailable())?,
                &fstat(&top).map_err(|_| unavailable())?,
            );
            if !same_root {
                return Err(unavailable());
            }
            let metadata =
                openat(CWD, &git_dir, DIR_FLAGS, Mode::empty()).map_err(|_| unavailable())?;
            let git_dir = if FileType::from_raw_mode(marker.st_mode) == FileType::Directory {
                PathBuf::from(".git")
            } else {
                git_dir
            };
            let repo = Self {
                root,
                marker,
                git_dir,
                metadata,
            };
            repo.check_identity().map_err(|_| unavailable())?;
            Ok(repo)
        })
        .await
    }

    fn check_identity(&self) -> io::Result<()> {
        let marker = statat(&self.root, ".git", AtFlags::SYMLINK_NOFOLLOW)?;
        let metadata = fstat(&self.metadata)?;
        let selected = statat(&self.root, &self.git_dir, AtFlags::SYMLINK_NOFOLLOW)?;
        if !same_file(&marker, &self.marker) || !same_file(&selected, &metadata) {
            return Err(Errno::STALE.into());
        }
        if self.git_dir == Path::new(".git") {
            return match statat(&self.metadata, "commondir", AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => Ok(()),
                Err(error) => Err(error.into()),
                Ok(_) => Err(Errno::INVAL.into()),
            };
        }

        let backlink = self.git_dir.join(metadata_path(&self.metadata, "gitdir")?);
        let backlink_parent = backlink.parent().ok_or(Errno::INVAL)?;
        if backlink.file_name() != Some(OsStr::new(".git"))
            || !same_file(
                &fstat(&self.root)?,
                &statat(CWD, backlink_parent, AtFlags::empty())?,
            )
            || !same_file(&marker, &statat(CWD, &backlink, AtFlags::SYMLINK_NOFOLLOW)?)
        {
            return Err(Errno::INVAL.into());
        }
        let common = self
            .git_dir
            .join(metadata_path(&self.metadata, "commondir")?);
        let name = self.git_dir.file_name().ok_or(Errno::INVAL)?;
        let registered = statat(
            CWD,
            common.join("worktrees").join(name),
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        if !same_file(&metadata, &registered) {
            return Err(Errno::INVAL.into());
        }
        Ok(())
    }

    async fn run(&self, args: &[&str], timeout: Duration) -> io::Result<Output> {
        let mut command = checkout_command(&self.git_dir);
        command.arg("--work-tree=.").args(args);
        run_command(&self.root, command, timeout).await
    }

    async fn confirm(self, unavailable: fn() -> Refused) -> Result<(), Refused> {
        blocking(move || self.check_identity().map_err(|_| unavailable())).await
    }
}

fn checkout_command(git_dir: &Path) -> Command {
    let mut command = Command::new("git");
    // A process environment may carry Git selectors, alternate indexes or config overrides.
    command
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["-c", "core.fsmonitor=false"]);
    command
}

async fn probe(root: &OwnedFd, flag: &str) -> io::Result<PathBuf> {
    let mut command = checkout_command(Path::new(".git"));
    command.args(["rev-parse", flag]);
    let mut bytes = stdout(run_command(root, command, PROBE_TIMEOUT).await?).ok_or(Errno::INVAL)?;
    if bytes.pop() != Some(b'\n') {
        return Err(Errno::INVAL.into());
    }
    let path = PathBuf::from(OsString::from_vec(bytes));
    if !path.is_absolute() {
        return Err(Errno::INVAL.into());
    }
    Ok(path)
}

fn metadata_path(directory: &OwnedFd, name: &str) -> io::Result<PathBuf> {
    let fd = openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    if FileType::from_raw_mode(fstat(&fd)?.st_mode) != FileType::RegularFile {
        return Err(Errno::INVAL.into());
    }
    let mut bytes = Vec::new();
    let limit = 16 * 1024;
    File::from(fd).take(limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 == limit || bytes.pop() != Some(b'\n') || bytes.is_empty() {
        return Err(Errno::INVAL.into());
    }
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn same_file(left: &Stat, right: &Stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

/// Reads the branch and porcelain against the same held checkout.
pub(crate) async fn status(root: PathBuf) -> Result<Value, Refused> {
    let unavailable =
        || Refused::detail(StatusCode::SERVICE_UNAVAILABLE, "Git status is unavailable");
    let root = blocking(move || {
        Target::resolve(&root, "")
            .and_then(Target::directory)
            .map_err(|_| unavailable())
    })
    .await?;
    let repo = Repository::verify(root, unavailable).await?;
    let (branch, changes) = try_join(
        repo.run(&["rev-parse", "--abbrev-ref", "HEAD"], PROBE_TIMEOUT),
        repo.run(
            &[
                "--literal-pathspecs",
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--",
            ],
            TIMEOUT,
        ),
    )
    .await
    .map_err(|_| unavailable())?;
    repo.confirm(unavailable).await?;
    let branch = stdout(branch)
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(unavailable)?;
    let changes = stdout(changes).ok_or_else(unavailable)?;
    let files = status_files(&changes).ok_or_else(unavailable)?;
    Ok(json!({"branch": py_strip(&branch), "files": files}))
}

/// Resolves the path before Git runs, then passes its original spelling as one literal argument.
pub(crate) async fn diff(root: PathBuf, path: String) -> Result<Value, Refused> {
    let unavailable =
        || Refused::detail(StatusCode::SERVICE_UNAVAILABLE, "Git diff is unavailable");
    let (root, path) = blocking(move || {
        let target = Target::resolve(&root, &path).map_err(|error| match error {
            PathError::Outside => {
                Refused::detail(StatusCode::FORBIDDEN, "Path traversal not allowed")
            }
            _ => unavailable(),
        })?;
        let root = target.root().map_err(|_| unavailable())?;
        Ok((root, path))
    })
    .await?;
    let repo = Repository::verify(root, unavailable).await?;
    let output = repo
        .run(
            &[
                "--literal-pathspecs",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD",
                "--",
                &path,
            ],
            TIMEOUT,
        )
        .await
        .ok()
        .and_then(stdout)
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(unavailable)?;
    repo.confirm(unavailable).await?;
    Ok(json!({"diff": output, "path": path}))
}

fn stdout(output: Output) -> Option<Vec<u8>> {
    output.status.success().then_some(output.stdout)
}

/// Porcelain v1 in NUL mode reports a rename's destination first, then its source.
fn status_files(raw: &[u8]) -> Option<Map<String, Value>> {
    let mut files = Map::new();
    if raw.is_empty() {
        return Some(files);
    }
    let mut records = raw.strip_suffix(b"\0")?.split(|&byte| byte == 0);
    while let Some(record) = records.next() {
        let [index, worktree, b' ', path @ ..] = record else {
            return None;
        };
        if path.is_empty() {
            return None;
        }
        if (matches!(index, b'R' | b'C') || matches!(worktree, b'R' | b'C'))
            && records.next()?.is_empty()
        {
            return None;
        }
        let code = [*index, *worktree];
        let code = std::str::from_utf8(&code).ok()?.trim();
        files.insert(
            std::str::from_utf8(path).ok()?.to_owned(),
            json!(if code.is_empty() { "?" } else { code }),
        );
    }
    Some(files)
}

/// The process group of a Git command that is not reaped. Dropping it kills the group.
struct Group(Option<Pid>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            // A group that is already empty needs no signal.
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
}

async fn read(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

fn search_path() -> OsString {
    let current = env::var_os("PATH").unwrap_or_default();
    let mut directories: Vec<PathBuf> = env::split_paths(&current)
        .filter(|directory| !directory.as_os_str().is_empty())
        .collect();
    for fallback in FALLBACK_PATHS.map(PathBuf::from) {
        if !directories.contains(&fallback) {
            directories.push(fallback);
        }
    }
    env::join_paths(directories).unwrap_or(current)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use rustix::process::{getpgid, test_kill_process_group};
    use tokio::time::{sleep, timeout};

    use super::*;

    const POLL: Duration = Duration::from_millis(10);
    const PATIENCE: Duration = Duration::from_secs(30);

    /// An alias makes Git start a shell, which is a child of the group's leader.
    #[tokio::test]
    async fn a_dropped_command_leaves_no_process() {
        let root = tempfile::tempdir().unwrap();
        let started = root.path().join("started");
        let alias = format!(
            "alias.hang=!echo $$ > '{0}.new' && mv '{0}.new' '{0}' && sleep 600",
            started.display()
        );
        let args = ["-c", &alias, "hang"];
        let group = async {
            loop {
                if let Ok(id) = fs::read_to_string(&started) {
                    return getpgid(Pid::from_raw(id.trim().parse().unwrap())).unwrap();
                }
                sleep(POLL).await;
            }
        };
        let held = File::open(root.path()).unwrap().into();
        let group = tokio::select! {
            ended = run(&held, &args) => panic!("Git ended early: {ended:?}"),
            group = group => group,
        };
        // `select!` dropped the command.
        assert_ne!(group, getpgid(None).unwrap(), "Git leads its own group");
        timeout(PATIENCE, async {
            while test_kill_process_group(group).is_ok() {
                sleep(POLL).await;
            }
        })
        .await
        .expect("the group is empty");
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_past_its_deadline_times_out() {
        let root = tempfile::tempdir().unwrap();
        let args = ["-c", "alias.hang=!sleep 600", "hang"];
        let held = File::open(root.path()).unwrap().into();
        let error = run(&held, &args).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
