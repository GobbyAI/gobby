//! Runs Git in a checkout under a deadline, as `src/gobby/utils/daemon_git.py` does.

use std::env;
use std::ffi::OsString;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::time::Duration;

use futures_util::future::try_join;
use gobby_core::held_directory;
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Where Git is looked for after the daemon's own `PATH`.
const FALLBACK_PATHS: [&str; 4] = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];

/// Runs `git` with `args` in the held directory `root`, whatever its name leads to by then. The
/// error is [`io::ErrorKind::TimedOut`] when it does not end in time. Git and its children are
/// killed then, and when the future is dropped.
pub(crate) async fn run(root: &OwnedFd, args: &[&str]) -> io::Result<Output> {
    let mut command = Command::new("git");
    held_directory::start_in(command.as_std_mut(), root.try_clone()?);
    let mut child = command
        .args(args)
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
    let output = tokio::time::timeout(TIMEOUT, finished)
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
    group.0 = None;
    Ok(output)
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
