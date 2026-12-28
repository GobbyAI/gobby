//! Runner tests that hold the launch, which only the crate's own seam can do.

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{DaemonGit, GitOutcome, control, launch, stream};

/// Stands in for `git status` under `GIT_TEST_DELAY=30` in the Python fake.
const SLEEPING_GIT: &str = "#!/bin/sh\nexec /bin/sleep 30\n";

/// Ports `test_deadline_includes_slow_spawn` (`tests/utils/test_daemon_git.py`). The
/// deadline passes while the launch is held, so the timeout names the spawning phase,
/// and the child that starts late is killed and reaped before the call returns.
#[tokio::test]
async fn deadline_includes_slow_spawn() {
    let root = tempfile::tempdir().expect("temp dir");
    let bin = root.path().join("bin");
    std::fs::create_dir(&bin).expect("bin dir");
    let fake = bin.join("git");
    std::fs::write(&fake, SLEEPING_GIT).expect("fake git");
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let git = DaemonGit::with_environment([("PATH", bin.into_os_string())]);
    let timeout = Duration::from_millis(20);
    let (mut plan, control) = git
        .prepare(vec!["status".into()], root.path(), timeout, None)
        .expect("a launch plan");
    plan.spawn_delay = Duration::from_millis(80);

    // `run`, with the plan held.
    let started = Instant::now();
    let worker = Arc::clone(&control);
    let report = launch(move || stream::run_worker(&plan, None, &worker));
    let outcome = tokio::time::timeout(
        Duration::from_millis(500),
        control::finish(&control, timeout, report, true),
    )
    .await
    .expect("the call returns within 0.5 s");
    let elapsed = started.elapsed();

    let stderr = match outcome {
        Err(GitOutcome::TimedOut {
            timeout: reported,
            stderr,
        }) => {
            assert_eq!(reported, timeout);
            stderr
        }
        Err(other) => panic!("expected a timeout: {other:?}"),
        Ok(_) => panic!("expected a timeout, and Git finished"),
    };
    assert!(
        elapsed >= Duration::from_millis(70) && elapsed < Duration::from_millis(500),
        "{elapsed:?}"
    );
    assert!(
        stderr.starts_with("Git timed out: phase=spawning pid=None elapsed_seconds="),
        "{stderr}"
    );
    // The held launch went ahead, and its child is gone, reaped as well as killed.
    let diagnostic = control.diagnostic(false);
    let pid: libc::pid_t = diagnostic
        .split(' ')
        .find_map(|field| field.strip_prefix("pid="))
        .and_then(|pid| pid.parse().ok())
        .unwrap_or_else(|| panic!("no child was spawned: {diagnostic}"));
    // SAFETY: signal 0 only checks whether `pid` exists; it delivers nothing.
    let exists = unsafe { libc::kill(pid, 0) } == 0;
    assert!(!exists, "child {pid} survived or was left unreaped");
}

/// A spool read error after the leader is reaped signals nobody. The reaped leader's pid,
/// which is also its group's id, may already name another process, so the error is
/// reported without a kill (security review F1, ruling ccc0c1e8). A group member that
/// outlives the leader stands in for that process: it must end by the test's SIGTERM,
/// never by the runner's SIGKILL.
#[test]
fn spool_error_after_reap_signals_no_group() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Command;

    let root = tempfile::tempdir().expect("temp dir");
    let git = DaemonGit::with_environment([("PATH", root.path().as_os_str().to_owned())]);
    let (_plan, control) = git
        .prepare(
            vec!["status".into()],
            root.path(),
            Duration::from_secs(30),
            None,
        )
        .expect("a launch plan");
    let mut leader = Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .expect("spawn the leader");
    let group = libc::pid_t::try_from(leader.id()).expect("leader pid");
    let mut member = Command::new("/bin/sleep")
        .arg("30")
        .process_group(group)
        .spawn()
        .expect("spawn a member of the leader's group");
    let member_pid = libc::pid_t::try_from(member.id()).expect("member pid");
    leader.kill().expect("end the leader");
    let status = leader.wait().expect("reap the leader");
    // A pipe cannot seek, so reading back the stderr spool fails with ESPIPE.
    let (reader, _writer) = std::io::pipe().expect("pipe");
    let unseekable = std::fs::File::from(std::os::fd::OwnedFd::from(reader));
    let stdout = tempfile::tempfile().expect("stdout spool");

    let report = stream::finish_stream(&control, &mut leader, Ok(status), stdout, unseekable);

    assert!(
        matches!(report, stream::Report::SpawnFailed(_)),
        "an unreadable spool is reported as a failure"
    );
    // SAFETY: `member` is this test's own unreaped child, so `member_pid` still names it.
    assert_eq!(unsafe { libc::kill(member_pid, libc::SIGTERM) }, 0);
    let ended = member.wait().expect("reap the member");
    assert_eq!(
        ended.signal(),
        Some(libc::SIGTERM),
        "the runner signalled the group of a leader it had already reaped"
    );
}
