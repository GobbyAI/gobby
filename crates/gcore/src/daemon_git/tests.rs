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
        control::finish(&control, timeout, report),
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
