use super::{GitChildError, GitExit, is_git_variable, run_git};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn scrub_removes_every_git_variable() {
    let names = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GITX", "PATH"].map(OsString::from);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;

        let invalid_git_name = OsString::from_vec(b"GIT_\xff".to_vec());
        let invalid_other_name = OsString::from_vec(b"OTHER_\xff".to_vec());
        assert!(is_git_variable(&invalid_git_name, false));
        assert!(!is_git_variable(&invalid_other_name, false));
    }

    let kept: Vec<_> = names
        .iter()
        .filter(|name| !is_git_variable(name, false))
        .map(OsString::as_os_str)
        .collect();
    assert_eq!(kept, [OsStr::new("GITX"), OsStr::new("PATH")]);
    assert!(!is_git_variable(OsStr::new("git_dir"), false));
    assert!(is_git_variable(OsStr::new("git_dir"), true));
}

#[test]
fn runs_in_root_with_binary_stdin_and_stdout() -> anyhow::Result<()> {
    let repo = init_repo()?;
    let root = repo.path().canonicalize()?;
    let bytes = b"binary\0blob\xff\n";
    fs::write(root.join("payload.bin"), bytes)?;
    let expected_hash = fixture_git(&root, &["hash-object", "--", "payload.bin"])?;
    let expected_top = fixture_git(&root, &["rev-parse", "--show-toplevel"])?;
    let actual_hash = run_git(
        &root,
        &["hash-object", "-w", "--stdin"].map(OsString::from),
        Some(bytes),
        GIT_TIMEOUT,
    );
    assert_eq!(
        actual_hash
            .as_ref()
            .map(|output| (output.status, output.stdout.as_slice())),
        Ok((GitExit::Code(0), expected_hash.as_slice())),
        "binary stdin must produce the same stored blob as hashing the fixture file",
    );

    let oid = OsString::from(std::str::from_utf8(&expected_hash)?.trim());
    let raw = run_git(
        &root,
        &[OsString::from("cat-file"), OsString::from("-p"), oid],
        None,
        GIT_TIMEOUT,
    );
    assert_eq!(
        raw.as_ref()
            .map(|output| (output.status, output.stdout.as_slice())),
        Ok((GitExit::Code(0), bytes.as_slice())),
        "cat-file stdout must preserve NUL and non-UTF-8 bytes",
    );

    let top = run_git(
        &root,
        &["rev-parse", "--show-toplevel"].map(OsString::from),
        None,
        GIT_TIMEOUT,
    );
    assert_eq!(
        top.as_ref()
            .map(|output| (output.status, output.stdout.as_slice())),
        Ok((GitExit::Code(0), expected_top.as_slice())),
        "Git must select the canonical temporary checkout",
    );
    Ok(())
}

#[test]
fn nonzero_exit_is_a_completed_result() -> anyhow::Result<()> {
    let repo = init_repo()?;
    let result = run_git(
        repo.path(),
        &["rev-parse", "--verify", "--quiet", "refs/heads/missing"].map(OsString::from),
        None,
        GIT_TIMEOUT,
    );
    assert_eq!(result.map(|output| output.status), Ok(GitExit::Code(1)));
    Ok(())
}

#[cfg(unix)]
#[test]
fn timeout_kills_and_reaps_the_leader() -> anyhow::Result<()> {
    use super::run_git_observed;
    use std::thread;
    use std::time::Instant;

    let repo = init_repo()?;
    let ready = repo.path().join("git-ready");
    let args = [
        "-c",
        "alias.wait-for-test=!touch git-ready; exec sleep 5",
        "wait-for-test",
    ]
    .map(OsString::from);
    let timeout = Duration::from_secs(2);
    let mut leader_pid = None;
    let mut child_ready = false;
    let result = run_git_observed(repo.path(), &args, timeout, |pid| {
        leader_pid = Some(pid);
        let ready_deadline = Instant::now() + timeout;
        while !ready.is_file() && Instant::now() < ready_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        child_ready = ready.is_file();
    });

    assert_eq!(result, Err(GitChildError::TimedOut));
    assert!(child_ready, "fixture must start before the timeout fires");
    let pid = libc::pid_t::try_from(leader_pid.ok_or_else(|| anyhow::anyhow!("missing Git PID"))?)?;
    assert!(pid > 0);
    // SAFETY: Signal 0 queries the exact positive PID without delivering a signal.
    let status = unsafe { libc::kill(pid, 0) };
    let error = std::io::Error::last_os_error();
    assert_eq!(status, -1, "the direct Git child must be gone");
    assert_eq!(
        error.raw_os_error(),
        Some(libc::ESRCH),
        "the leader must be reaped"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn timeout_reaps_the_whole_git_tree() -> anyhow::Result<()> {
    use std::thread;
    use std::time::Instant;

    // Git runs the alias shell, and the shell's inner `sh` (exec'd into sleep) is a
    // grandchild of Git. `; true` stops the alias shell from exec-ing the inner shell
    // as its last command, which would make the descendant the direct child itself.
    // The alias shell first points its own streams at /dev/null, so neither it nor the
    // descendant holds a pipe the runner reads, and only the timeout, never a pipe left
    // open, decides when `run_git` returns.
    // The 5s timeout leaves the pid file ~4s to appear, far beyond a shell start.
    // The test never signals the descendant: on a failing run the bounded sleep exits
    // by itself within 25s.
    const TREE_TIMEOUT: Duration = Duration::from_secs(5);
    const PID_READY: Duration = Duration::from_secs(4);
    const GONE: Duration = Duration::from_secs(2);

    let repo = init_repo()?;
    let pid_file = repo.path().join("descendant.pid");
    let args = [
        "-c",
        "alias.tree-test=!exec </dev/null >/dev/null 2>&1; sh -c 'echo $$ > descendant.pid; exec sleep 25'; true",
        "tree-test",
    ]
    .map(OsString::from);
    let root = repo.path().to_path_buf();
    let runner = thread::spawn(move || run_git(&root, &args, None, TREE_TIMEOUT));

    let ready_deadline = Instant::now() + PID_READY;
    let pid = loop {
        if let Some(pid) = read_recorded_pid(&pid_file) {
            break pid;
        }
        anyhow::ensure!(
            Instant::now() < ready_deadline,
            "the descendant must record its pid before the timeout fires",
        );
        thread::sleep(Duration::from_millis(10));
    };

    let result = runner
        .join()
        .map_err(|_| anyhow::anyhow!("run_git thread panicked"))?;
    assert_eq!(result, Err(GitChildError::TimedOut));

    let gone_deadline = Instant::now() + GONE;
    while process_alive(pid) && Instant::now() < gone_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !process_alive(pid),
        "descendant {pid} of the timed-out Git command is still alive",
    );
    Ok(())
}

#[cfg(unix)]
fn read_recorded_pid(path: &Path) -> Option<i32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether `pid` exists and is not a zombie.
#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    // SAFETY: Signal 0 queries the exact PID without delivering a signal.
    let exists = unsafe { libc::kill(pid, 0) == 0 };
    let zombie = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .trim_start()
                .starts_with('Z')
        });
    exists && !zombie
}

fn init_repo() -> anyhow::Result<tempfile::TempDir> {
    let repo = tempfile::tempdir()?;
    fixture_git(repo.path(), &["init", "--quiet"])?;
    Ok(repo)
}

fn fixture_git(root: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut git = Command::new("git");
    git.arg("-C").arg(root).args(args);
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            git.env_remove(name);
        }
    }
    let output = git.output()?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {args:?} exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(output.stdout)
}
