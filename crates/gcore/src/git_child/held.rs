use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::future::Future;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;

const FALLBACK_PATHS: [&str; 4] = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];

tokio::task_local! {
    static MUTATION_LOCKS: Vec<File>;
}

/// Carry close-released checkout locks into every held Git child in this scope.
pub async fn with_mutation_locks<T>(locks: Vec<File>, work: impl Future<Output = T>) -> T {
    MUTATION_LOCKS.scope(locks, work).await
}

/// Retain each open file description through exec, even if the daemon dies first.
pub fn inherit_mutation_locks(
    command: &mut std::process::Command,
    locks: &[&File],
) -> io::Result<()> {
    let inherited = locks
        .iter()
        .map(|file| file.try_clone())
        .collect::<io::Result<Vec<_>>>()?;
    if !inherited.is_empty() {
        // SAFETY: only the forked child clears close-on-exec. The copies owned by
        // the command keep the descriptors valid, and fcntl is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                for file in &inherited {
                    if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    Ok(())
}

/// [`run_git_in_held_directory`] that keeps at most `cap` bytes from each pipe and fails,
/// with no partial output, when either pipe carries more.
pub async fn run_git_in_held_directory_capped(
    root: &OwnedFd,
    command: Command,
    timeout: Duration,
    cap: u64,
) -> io::Result<Output> {
    run_in_held_directory(root, command, timeout, Some(cap)).await
}

/// Run a caller-configured Git command under a deadline in the held directory.
/// Repository and Git configuration admission belong to the caller.
pub async fn run_git_in_held_directory(
    root: &OwnedFd,
    command: Command,
    timeout: Duration,
) -> io::Result<Output> {
    run_in_held_directory(root, command, timeout, None).await
}

async fn run_in_held_directory(
    root: &OwnedFd,
    mut command: Command,
    timeout: Duration,
    cap: Option<u64>,
) -> io::Result<Output> {
    crate::held_directory::start_in(command.as_std_mut(), root.try_clone()?);
    if let Ok(result) = MUTATION_LOCKS.try_with(|locks| {
        let files: Vec<_> = locks.iter().collect();
        inherit_mutation_locks(command.as_std_mut(), &files)
    }) {
        result?;
    }
    let mut child = command
        .env("PATH", search_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    // Signal the group before dropping the child that owns its unreaped leader.
    let mut group = Group(child.id().and_then(|id| id.try_into().ok()));
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let finished = async {
        // A pipe past its cap fails the join at once; the group drop then kills the child.
        let (stdout, stderr) = tokio::try_join!(read(stdout, cap), read(stderr, cap))?;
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

struct Group(Option<libc::pid_t>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(group) = self.0.filter(|&group| group > 0) {
            // SAFETY: the child was started as its own process group and remains unreaped.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
    }
}

async fn read(pipe: Option<impl AsyncRead + Unpin>, cap: Option<u64>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let Some(mut pipe) = pipe else {
        return Ok(bytes);
    };
    let Some(cap) = cap else {
        pipe.read_to_end(&mut bytes).await?;
        return Ok(bytes);
    };
    // One byte past the cap is enough to know the pipe carries more.
    pipe.take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > cap {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "child output past its cap",
        ));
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
    use std::fs::File;

    use super::*;

    #[test]
    fn capped_run_refuses_a_pipe_past_its_cap() {
        let directory = tempfile::tempdir().expect("held directory");
        let root = OwnedFd::from(File::open(directory.path()).expect("open held directory"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("capped run runtime");
        let run = |script: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            runtime.block_on(run_git_in_held_directory_capped(
                &root,
                command,
                Duration::from_secs(10),
                4,
            ))
        };

        let within = run("printf 1234; printf 5678 >&2").expect("output at the cap");
        assert_eq!(
            (within.stdout.as_slice(), within.stderr.as_slice()),
            (&b"1234"[..], &b"5678"[..])
        );
        assert!(run("printf 12345").is_err(), "stdout past the cap");
        assert!(run("printf 12345 >&2").is_err(), "stderr past the cap");
    }
}
