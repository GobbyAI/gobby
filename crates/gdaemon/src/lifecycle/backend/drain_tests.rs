//! The drains outside a stop: the Rust-mode drain over `BackendChild::drain_until`, and Python
//! mode's unchanged sleep. Also the sweep after a spontaneous exit, and when Darwin's EPERM on a
//! group sweep may be taken for completion.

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
        backend.drain_until(|sigterm_at| sigterm_at + budget::WORKER_WAIT, || {}),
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
    assert_eq!(
        backend.leader_unreaped_at_sweep,
        Some(true),
        "the exited leader still pins its group ID at the sweep"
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
        backend.drain_until(|sigterm_at| sigterm_at + budget::WORKER_WAIT, || {}),
    )
    .await;
    let elapsed = started.elapsed();
    let descendant_gone = gone_within(descendant, Duration::from_secs(2)).await;
    assert!(
        matches!(drained, Ok(Ok(_))),
        "the drain returns after the leader's exit: {drained:?}"
    );
    assert!(
        elapsed >= group_exit::GROUP_EXIT_WAIT,
        "the descendant keeps the whole group wait before the kill: {elapsed:?}"
    );
    assert!(
        elapsed < group_exit::GROUP_EXIT_WAIT + budget::KILL_REAP + Duration::from_millis(500),
        "the kill and reap follow the group wait: {elapsed:?}"
    );
    assert!(
        descendant_gone,
        "the sweep kills the TERM-ignoring descendant left in the group"
    );
    Ok(())
}

/// Exits at SIGTERM, and leaves a member that takes 300 ms of cleanup at SIGTERM and then exits
/// on its own, as a pool's resource tracker does when it unlinks its semaphores.
const MEMBER_CLEANS_UP: &str = r#"(trap 'sleep 0.3; touch "$GOBBY_HOME/cleaned"; exit 0' TERM; echo $$ > "$GOBBY_HOME/member"; while :; do sleep 0.05; done) & trap 'exit 0' TERM; echo $$ > "$GOBBY_HOME/ready"; while :; do sleep 0.05; done"#;

#[tokio::test]
async fn member_leaving_inside_the_group_wait_is_not_killed() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), MEMBER_CLEANS_UP).await?;
    let member = written_pid(&home.path().join("member")).await?;
    written_pid(&home.path().join("ready")).await?;
    let cleaned = home.path().join("cleaned");
    let fenced_before_cleanup = std::cell::Cell::new(None);
    let started = Instant::now();
    let drained = timeout(
        DRAIN_CAP,
        backend.drain_until(
            |sigterm_at| sigterm_at + budget::WORKER_WAIT,
            || fenced_before_cleanup.set(Some(!cleaned.exists())),
        ),
    )
    .await;
    let elapsed = started.elapsed();
    let member_gone = gone_within(member, Duration::from_secs(2)).await;
    assert!(matches!(drained, Ok(Ok(_))), "the drain ends: {drained:?}");
    assert_eq!(
        fenced_before_cleanup.get(),
        Some(true),
        "admission is fenced at the leader's exit, before the group wait"
    );
    assert!(
        cleaned.exists(),
        "the member finished its cleanup inside the group wait instead of being killed"
    );
    assert!(member_gone, "the member left on its own");
    assert!(
        elapsed < group_exit::GROUP_EXIT_WAIT,
        "the wait ends once the group is empty: {elapsed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn stop_drain_gives_a_leaving_member_the_group_wait() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), MEMBER_CLEANS_UP).await?;
    let member = written_pid(&home.path().join("member")).await?;
    written_pid(&home.path().join("ready")).await?;
    let signalled = backend.signal_owned_group(libc::SIGTERM)?;
    let deadline = Instant::now() + budget::WORKER_WAIT;
    let (terminated, _wait_ended) = tokio::sync::oneshot::channel();
    let started = Instant::now();
    let drained = timeout(
        DRAIN_CAP,
        stop::end_worker(
            &mut backend,
            signalled,
            deadline,
            deadline + budget::KILL_REAP,
            terminated,
            || {},
        ),
    )
    .await;
    let elapsed = started.elapsed();
    let member_gone = gone_within(member, Duration::from_secs(2)).await;
    assert!(
        matches!(&drained, Ok(Ok(ended)) if !ended.leader_killed),
        "the stop drain returns the leader's own exit: {drained:?}"
    );
    assert!(
        home.path().join("cleaned").exists(),
        "the member finished its cleanup inside the group wait instead of being killed"
    );
    assert!(member_gone, "the member left on its own");
    assert!(
        elapsed < group_exit::GROUP_EXIT_WAIT,
        "the wait ends once the group is empty: {elapsed:?}"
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
        backend.drain_until(|sigterm_at| sigterm_at + wait, || {}),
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
        backend.drain_until(|sigterm_at| sigterm_at + wait, || {}),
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
    let drained = timeout(DRAIN_CAP, supervisor.drain_child(&mut backend, || {})).await;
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
    let drained = timeout(DRAIN_CAP, supervisor.drain_child(&mut backend, || {})).await;
    let elapsed = started.elapsed();
    assert!(matches!(drained, Ok(Ok(_))), "the drain ends: {drained:?}");
    assert!(
        elapsed >= drain_timeout,
        "Python mode sleeps its whole drain timeout even after the leader exits: {elapsed:?}"
    );
    Ok(())
}

/// Ignores SIGTERM and leaves a holder of its stderr in a session of its own, outside the group,
/// so the stderr settle runs its whole bound after the sweep.
const STDERR_ESCAPES: &str = r#"trap '' TERM; perl -e 'use POSIX; POSIX::setsid(); sleep 60' & echo $! > "$GOBBY_HOME/holder"; echo $$ > "$GOBBY_HOME/ready"; exec sleep 60"#;

#[tokio::test]
async fn reap_and_stderr_settle_share_the_kill_reap_window() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), STDERR_ESCAPES).await?;
    let holder = written_pid(&home.path().join("holder")).await?;
    written_pid(&home.path().join("ready")).await?;
    let wait = Duration::from_millis(300);
    let started = Instant::now();
    let drained = timeout(
        DRAIN_CAP,
        backend.drain_until(|sigterm_at| sigterm_at + wait, || {}),
    )
    .await;
    let elapsed = started.elapsed();
    // SAFETY: the holder is the test's own descendant, in a session the test made for it.
    unsafe { libc::kill(holder, libc::SIGKILL) };
    assert!(matches!(drained, Ok(Ok(_))), "the drain ends: {drained:?}");
    assert!(
        elapsed < wait + budget::KILL_REAP + Duration::from_millis(150),
        "the kill, the reap and the stderr settle end by reap_end: {elapsed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn spontaneous_exit_sweeps_group_before_reaping_leader() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), LEAVES_DESCENDANT).await?;
    let descendant = written_pid(&home.path().join("descendant")).await?;
    let exited = timeout(DRAIN_CAP, backend.wait_and_sweep()).await;
    let descendant_gone = gone_within(descendant, Duration::from_secs(2)).await;
    assert!(
        matches!(&exited, Ok(Ok(status)) if status.success()),
        "the leader's own exit is returned: {exited:?}"
    );
    assert_eq!(
        backend.leader_unreaped_at_sweep,
        Some(true),
        "the group is swept while the exited leader still pins its group ID"
    );
    assert!(
        descendant_gone,
        "the sweep kills the descendant left in the group"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn exited_leader_group_with_live_descendant_is_not_complete() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let backend = spawn_shell(home.path(), LEAVES_DESCENDANT).await?;
    let descendant = written_pid(&home.path().join("descendant")).await?;
    let group = backend.group.context("the child owns its group")?;
    let end = Instant::now() + Duration::from_secs(2);
    while !child::leader_has_exited(group) {
        anyhow::ensure!(Instant::now() < end, "the leader never exited");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let live_while_descendant_runs = !child::group_is_complete(group);
    // SAFETY: the descendant is the test's own child process, still in the owned group.
    unsafe { libc::kill(descendant, libc::SIGKILL) };
    let descendant_gone = gone_within(descendant, Duration::from_secs(2)).await;
    assert!(
        live_while_descendant_runs,
        "an exited leader does not make a group with a running member complete"
    );
    assert!(descendant_gone, "the descendant is killed");
    assert!(
        child::group_is_complete(group),
        "a group whose only member is the zombie leader is complete"
    );
    Ok(())
}

/// Waits until the owned group's leader has exited, without reaping it.
#[cfg(target_os = "macos")]
async fn leader_exit(group: i32) -> anyhow::Result<()> {
    let end = Instant::now() + Duration::from_secs(2);
    while !child::leader_has_exited(group) {
        anyhow::ensure!(Instant::now() < end, "the leader never exited");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// Classifying Darwin's EPERM on a zombie-leader group must not reap the leader, and a group
/// taken for complete is no longer owned, so nothing signals its ID after the reap.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn completed_group_signal_leaves_leader_unreaped_and_drops_the_group() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), "exit 0").await?;
    let group = backend.group.context("the child owns its group")?;
    leader_exit(group).await?;
    // Give waitpid time to report the exit, so a reaping classification would reap it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let signalled = backend.signal_owned_group(libc::SIGKILL);
    assert!(
        matches!(signalled, Ok(false)),
        "an all-zombie group reads as complete: {signalled:?}"
    );
    assert!(
        backend.child.id().is_some(),
        "the classification leaves the leader unreaped"
    );
    assert_eq!(backend.group, None, "a completed group is no longer owned");
    Ok(())
}

/// A group ID with no member left lists nothing, which proves nothing about the group.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn memberless_group_is_not_complete() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut backend = spawn_shell(home.path(), "exit 0").await?;
    // Disown the group before the reap, so Drop never signals the released ID.
    let group = backend.group.take().context("the child owns its group")?;
    timeout(DRAIN_CAP, backend.child.wait()).await??;
    assert!(
        !child::group_is_complete(group),
        "an empty listing cannot be told from a failed one"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
const LEADER: libc::pid_t = 4_000;

/// Whether `group_is_complete_from` accepts `listing`; `None` is an unreadable listing.
#[cfg(target_os = "macos")]
fn accepts(listing: Option<Vec<libc::pid_t>>) -> bool {
    let mut calls = 0;
    let complete = child::group_is_complete_from(LEADER, || {
        calls += 1;
        listing
    });
    assert_eq!(calls, 1, "the rule reads one listing");
    complete
}

#[cfg(target_os = "macos")]
#[test]
fn zombie_leader_alone_is_complete() {
    assert!(accepts(Some(vec![LEADER])));
}

#[cfg(target_os = "macos")]
#[test]
fn listing_without_the_leader_is_not_complete() {
    assert!(
        !accepts(Some(vec![])),
        "the unreaped leader is always listed, so an empty listing is libproc's failure-zero"
    );
    assert!(!accepts(Some(vec![LEADER + 1])));
}

#[cfg(target_os = "macos")]
#[test]
fn unreadable_listing_is_not_complete() {
    assert!(!accepts(None));
}

#[cfg(target_os = "macos")]
#[test]
fn non_leader_member_is_not_complete() {
    assert!(
        !accepts(Some(vec![LEADER, LEADER + 1])),
        "only the unreaped leader's PID is pinned, so no probe of another PID proves its process"
    );
}
