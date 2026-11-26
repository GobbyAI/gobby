//! The drains outside a stop: the Rust-mode drain over `BackendChild::drain_until`, and Python
//! mode's unchanged sleep.

use super::*;
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::stop::budget;
use tokio::time::timeout;

/// Exits at SIGTERM. Its foreground `sleep` shares the group, so it ends at the same signal.
const TERM_EXITS: &str =
    r#"trap 'exit 0' TERM; echo $$ > "$GOBBY_HOME/ready"; while :; do sleep 0.05; done"#;
/// Ignores SIGTERM: the exec'd `sleep` keeps the ignored disposition.
const TERM_IGNORED: &str = r#"trap '' TERM; echo $$ > "$GOBBY_HOME/ready"; exec sleep 60"#;
/// Exits at once and leaves a SIGTERM-ignoring descendant in its group.
const LEAVES_DESCENDANT: &str =
    r#"trap '' TERM; sleep 60 & echo $! > "$GOBBY_HOME/descendant"; exit 0"#;

/// How long a test waits for a drain that its assertion bounds far more tightly.
const DRAIN_CAP: Duration = Duration::from_secs(3);

fn shell_config(home: &Path, script: &str) -> BackendConfig {
    let argv = serde_json::to_string(&["/bin/sh", "-c", script]).expect("argv encodes");
    BackendConfig::from_command_json(home, Some(&argv)).expect("backend config")
}

async fn spawn_shell(home: &Path, script: &str) -> anyhow::Result<BackendChild> {
    BackendChild::spawn(&shell_config(home, script), None).await
}

fn supervisor(home: &Path, mode: RunnerMode, drain_timeout: Duration) -> BackendSupervisor {
    let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
        .expect("pid file is writable")
        .expect("fresh pid file is claimable");
    let mut config = shell_config(home, "exit 0");
    config.drain_timeout = drain_timeout;
    BackendSupervisor::with_runner(None, claim, config, mode)
}

/// The PID a script wrote to `path`, once it is there.
async fn written_pid(path: &Path) -> anyhow::Result<i32> {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return Ok(pid);
        }
        anyhow::ensure!(Instant::now() < end, "{} was never written", path.display());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn gone(pid: i32) -> bool {
    // SAFETY: signal zero only probes the test's own isolated child.
    let probed = unsafe { libc::kill(pid, 0) };
    probed == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Whether `pid` is gone within `within`. An orphaned descendant is reaped by init.
async fn gone_within(pid: i32, within: Duration) -> bool {
    let end = Instant::now() + within;
    while Instant::now() < end {
        if gone(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    gone(pid)
}

#[tokio::test]
async fn drain_sweeps_group_and_returns_when_leader_exits_before_deadline() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), TERM_EXITS).await?;
    written_pid(&home.path().join("ready")).await?;
    let started = Instant::now();
    let drained = timeout(
        DRAIN_CAP,
        backend.drain_until(|sigterm_at| sigterm_at + budget::WORKER_WAIT),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        matches!(drained, Ok(Ok(_))),
        "the drain returns once the leader exits, long before its 28 s deadline: {drained:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "the drain took {elapsed:?} for a leader that exits at SIGTERM"
    );
    assert!(
        backend.group.is_none(),
        "the group is swept before the reap, even though the leader exited first"
    );
    Ok(())
}

#[tokio::test]
async fn early_leader_exit_kills_surviving_same_group_descendant() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), LEAVES_DESCENDANT).await?;
    let descendant = written_pid(&home.path().join("descendant")).await?;
    let started = Instant::now();
    let drained = timeout(
        DRAIN_CAP,
        backend.drain_until(|sigterm_at| sigterm_at + budget::WORKER_WAIT),
    )
    .await;
    let elapsed = started.elapsed();
    let descendant_gone = gone_within(descendant, Duration::from_secs(2)).await;
    assert!(
        matches!(drained, Ok(Ok(_))),
        "the drain returns after the leader's exit: {drained:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "the drain took {elapsed:?}; it polls the exited leader every 50 ms"
    );
    assert!(
        descendant_gone,
        "the sweep kills the TERM-ignoring descendant left in the group"
    );
    Ok(())
}

#[tokio::test]
async fn rust_mode_drain_kills_term_ignoring_worker_at_its_deadline() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), TERM_IGNORED).await?;
    let pid = written_pid(&home.path().join("ready")).await?;
    let wait = Duration::from_millis(400);
    let started = Instant::now();
    let drained = timeout(
        DRAIN_CAP,
        backend.drain_until(|sigterm_at| sigterm_at + wait),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        matches!(drained, Ok(Ok(_))),
        "the drain kills and reaps at its deadline: {drained:?}"
    );
    assert!(
        elapsed >= wait,
        "the worker keeps its whole wait: {elapsed:?}"
    );
    assert!(
        elapsed < wait + budget::KILL_REAP + Duration::from_millis(500),
        "the kill and reap follow the deadline: {elapsed:?}"
    );
    assert!(gone(pid), "the TERM-ignoring worker is killed and reaped");
    Ok(())
}

#[tokio::test]
async fn no_group_wait_is_bounded() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), TERM_IGNORED).await?;
    let pid = written_pid(&home.path().join("ready")).await?;
    // No owned group, as when `signal_owned_group` finds none.
    backend.group = None;
    let wait = Duration::from_millis(300);
    let started = Instant::now();
    let drained = timeout(
        DRAIN_CAP,
        backend.drain_until(|sigterm_at| sigterm_at + wait),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        matches!(drained, Ok(Ok(_))),
        "a drain with no group still ends at its deadline: {drained:?}"
    );
    assert!(
        elapsed < wait + budget::KILL_REAP + Duration::from_millis(500),
        "the no-group wait took {elapsed:?}"
    );
    assert!(gone(pid), "the leader is killed and reaped at the deadline");
    Ok(())
}

#[tokio::test]
async fn rust_mode_supervisor_drains_with_the_rust_mode_drain() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = supervisor(home.path(), RunnerMode::Rust, Duration::from_secs(2));
    let mut backend = spawn_shell(home.path(), TERM_EXITS).await?;
    written_pid(&home.path().join("ready")).await?;
    let started = Instant::now();
    let drained = timeout(DRAIN_CAP, supervisor.drain_child(&mut backend)).await;
    let elapsed = started.elapsed();
    assert!(matches!(drained, Ok(Ok(_))), "the drain ends: {drained:?}");
    assert!(
        elapsed < Duration::from_secs(1),
        "a Rust-mode drain ends at the leader's exit, not after the Python drain timeout: \
         {elapsed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn python_mode_drain_keeps_seventeen_second_sleep() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    assert_eq!(
        shell_config(home.path(), "exit 0").drain_timeout,
        Duration::from_secs(17),
        "Python mode's drain timeout is unchanged"
    );
    let drain_timeout = Duration::from_millis(300);
    let supervisor = supervisor(home.path(), RunnerMode::Python, drain_timeout);
    let mut backend = spawn_shell(home.path(), TERM_EXITS).await?;
    written_pid(&home.path().join("ready")).await?;
    let started = Instant::now();
    let drained = timeout(DRAIN_CAP, supervisor.drain_child(&mut backend)).await;
    let elapsed = started.elapsed();
    assert!(matches!(drained, Ok(Ok(_))), "the drain ends: {drained:?}");
    assert!(
        elapsed >= drain_timeout,
        "Python mode sleeps its whole drain timeout even after the leader exits: {elapsed:?}"
    );
    Ok(())
}
